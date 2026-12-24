use std::path::{Path, PathBuf};

use contract::{Location, Result};

use super::patterns::{WorkspacePatterns, patterns_from_field};

/// Where a command started in `invocation_dir` runs: the nearest directory with a
/// `package.json`, and the workspace containing it. The first ancestor with a `workspaces` field
/// decides: the project belongs to it when its globs match, and is standalone otherwise.
pub fn locate(invocation_dir: &Path) -> Result<Location> {
    let project = invocation_dir
        .ancestors()
        .find(|dir| dir.join("package.json").is_file())
        .unwrap_or(invocation_dir)
        .to_path_buf();
    let root = workspace_root(&project)?.unwrap_or_else(|| project.clone());
    Ok(Location {
        invocation_dir: invocation_dir.to_path_buf(),
        project,
        root,
    })
}

fn workspace_root(project: &Path) -> Result<Option<PathBuf>> {
    for candidate in project.ancestors() {
        let Some(globs) = declared_workspaces(candidate) else {
            continue;
        };
        let patterns = WorkspacePatterns::parse(&globs)?;
        let dir = relative_dir(candidate, project);
        let is_member = dir.is_empty() || patterns.matches(&dir);
        return Ok(is_member.then(|| candidate.to_path_buf()));
    }
    Ok(None)
}

/// An unreadable or invalid ancestor `package.json` declares nothing; commands report a broken
/// manifest of their own project when they read it.
pub(super) fn declared_workspaces(dir: &Path) -> Option<Vec<String>> {
    let content = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let manifest: serde_json::Value = serde_json::from_str(&content).ok()?;
    patterns_from_field(manifest.get("workspaces")?)
}

/// `path` below `root`, with `/` separators; empty for the root itself.
pub(crate) fn relative_dir(root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    let parts: Vec<String> = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    fn write_manifest(root: &TempDir, dir: &str, manifest: Value) -> PathBuf {
        let path = root.path().join(dir);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("package.json"), manifest.to_string()).unwrap();
        path
    }

    #[test]
    fn test_a_standalone_project_is_its_own_root() {
        let temp = tempfile::tempdir().unwrap();
        let project = write_manifest(&temp, "app", json!({ "name": "app" }));
        let src = project.join("src/components");
        std::fs::create_dir_all(&src).unwrap();

        let location = locate(&src).unwrap();

        assert_eq!(location.invocation_dir, src);
        assert_eq!(location.project, project);
        assert_eq!(location.root, project);
    }

    #[test]
    fn test_a_directory_without_a_manifest_is_the_project() {
        let temp = tempfile::tempdir().unwrap();

        let location = locate(temp.path()).unwrap();

        assert_eq!(location, Location::standalone(temp.path().to_path_buf()));
    }

    #[test]
    fn test_finds_the_workspace_of_a_member() {
        let temp = tempfile::tempdir().unwrap();
        let root = write_manifest(&temp, "repo", json!({ "workspaces": ["packages/*"] }));
        let ui = write_manifest(&temp, "repo/packages/ui", json!({ "name": "ui" }));
        let src = ui.join("src");
        std::fs::create_dir_all(&src).unwrap();

        let location = locate(&src).unwrap();

        assert_eq!(location.project, ui);
        assert_eq!(location.root, root);
    }

    #[test]
    fn test_the_workspace_root_is_its_own_project() {
        let temp = tempfile::tempdir().unwrap();
        let root = write_manifest(
            &temp,
            "repo",
            json!({ "workspaces": { "packages": ["libs/*"] } }),
        );

        let location = locate(&root).unwrap();

        assert_eq!(location.project, root);
        assert_eq!(location.root, root);
    }

    #[test]
    fn test_a_project_outside_the_globs_is_standalone() {
        let temp = tempfile::tempdir().unwrap();
        write_manifest(&temp, "repo", json!({ "workspaces": ["packages/*"] }));
        let example = write_manifest(&temp, "repo/examples/basic", json!({ "name": "basic" }));
        let excluded = write_manifest(&temp, "repo/packages/legacy", json!({ "name": "legacy" }));
        write_manifest(
            &temp,
            "repo2",
            json!({ "workspaces": ["packages/*", "!packages/legacy"] }),
        );
        let excluded_member = write_manifest(&temp, "repo2/packages/legacy", json!({}));

        assert_eq!(locate(&example).unwrap().root, example);
        assert_eq!(locate(&excluded).unwrap().root, temp.path().join("repo"));
        assert_eq!(locate(&excluded_member).unwrap().root, excluded_member);
    }

    #[test]
    fn test_the_nearest_workspaces_field_decides() {
        let temp = tempfile::tempdir().unwrap();
        write_manifest(&temp, "outer", json!({ "workspaces": ["**"] }));
        let inner = write_manifest(&temp, "outer/inner", json!({ "workspaces": ["pkgs/*"] }));
        let member = write_manifest(&temp, "outer/inner/pkgs/a", json!({ "name": "a" }));

        assert_eq!(locate(&member).unwrap().root, inner);
    }

    #[test]
    fn test_ignores_broken_ancestor_manifests() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("package.json"), "{ not json").unwrap();
        let app = write_manifest(&temp, "app", json!({ "name": "app" }));

        assert_eq!(locate(&app).unwrap().root, app);
    }

    #[test]
    fn test_invalid_patterns_are_an_error() {
        let temp = tempfile::tempdir().unwrap();
        write_manifest(&temp, "repo", json!({ "workspaces": ["../*"] }));
        let member = write_manifest(&temp, "repo/packages/ui", json!({}));

        let error = locate(&member).unwrap_err();

        assert_eq!(
            error.to_string(),
            "invalid workspaces pattern \"../*\": patterns must stay inside the workspace"
        );
    }
}
