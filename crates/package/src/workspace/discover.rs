use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use contract::{PackageError, Result, WorkspaceError};

use super::locate::{declared_workspaces, relative_dir};
use super::patterns::WorkspacePatterns;
use crate::PackageJson;

/// The key of the root package in [`Workspace::packages`].
pub const ROOT_DIR: &str = ".";

/// Every package of a workspace: the root and each directory its `workspaces` globs match.
/// A project without a `workspaces` field is a workspace of one.
#[derive(Debug, Clone)]
pub struct Workspace {
    pub root: PathBuf,
    /// Keyed by directory relative to the root, with `/` separators; the root is `"."`.
    pub packages: BTreeMap<String, WorkspacePackage>,
    /// Problems worth telling the user about that don't stop a command.
    pub warnings: Vec<String>,
    by_name: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct WorkspacePackage {
    pub dir: String,
    pub manifest: PackageJson,
}

impl Workspace {
    /// Whether the package.json in `root` has a `workspaces` field. One that can't be read doesn't.
    pub fn is_declared_in(root: &Path) -> bool {
        declared_workspaces(root).is_some()
    }

    pub fn discover(root: &Path) -> Result<Self> {
        let root_manifest = read_manifest(root)?;
        let shape_warning = root_manifest.has_malformed_workspaces().then(|| {
            "ignoring \"workspaces\" in package.json: it must be an array of patterns, like [\"packages/*\"]"
                .to_string()
        });
        let globs = root_manifest.workspace_patterns().unwrap_or_default();
        let patterns = WorkspacePatterns::parse(&globs)?;

        let mut packages = BTreeMap::from([(
            ROOT_DIR.to_string(),
            WorkspacePackage {
                dir: ROOT_DIR.to_string(),
                manifest: root_manifest,
            },
        )]);
        let mut search = Search {
            patterns: &patterns,
            visited: HashSet::from([canonical(root)]),
            found: Vec::new(),
            nested: Vec::new(),
        };
        search.walk(root, &[])?;
        let Search { found, nested, .. } = search;
        for (dir, manifest) in found {
            packages.insert(dir.clone(), WorkspacePackage { dir, manifest });
        }

        let nested_warnings = nested
            .iter()
            .filter(|dir| is_wanted(&patterns, dir))
            .map(|dir| {
                format!("{dir} is its own workspace; it and everything below it is skipped")
            });
        let missing_warnings = patterns
            .literal_dirs()
            .filter(|dir| {
                !nested
                    .iter()
                    .any(|workspace| Path::new(dir).starts_with(workspace))
            })
            .filter(|dir| !packages.contains_key(*dir))
            .map(|dir| {
                format!(
                    "workspaces pattern \"{dir}\" matches no package: {dir}/package.json is missing"
                )
            });
        let warnings = shape_warning
            .into_iter()
            .chain(nested_warnings)
            .chain(missing_warnings)
            .collect();
        let by_name = index_names(&packages)?;
        Ok(Self {
            root: root.to_path_buf(),
            packages,
            warnings,
            by_name,
        })
    }

    pub fn by_name(&self, name: &str) -> Option<&WorkspacePackage> {
        self.packages.get(self.by_name.get(name)?)
    }

    /// Every package but the root.
    pub fn members(&self) -> impl Iterator<Item = &WorkspacePackage> {
        self.packages
            .values()
            .filter(|package| package.dir != ROOT_DIR)
    }

    /// The package whose directory holds `path`: the deepest one, so a nested package wins over
    /// the one around it.
    pub fn containing(&self, path: &Path) -> Option<&WorkspacePackage> {
        let relative = path.strip_prefix(&self.root).ok()?;
        let dir = relative_dir(Path::new(""), relative);
        let parts: Vec<&str> = dir.split('/').filter(|part| !part.is_empty()).collect();
        (0..=parts.len())
            .rev()
            .map(|depth| match depth {
                0 => ROOT_DIR.to_string(),
                _ => parts[..depth].join("/"),
            })
            .find_map(|candidate| self.packages.get(&candidate))
    }

    pub fn dir_of(&self, package: &WorkspacePackage) -> PathBuf {
        match package.dir.as_str() {
            ROOT_DIR => self.root.clone(),
            dir => self.root.join(dir),
        }
    }
}

impl WorkspacePackage {
    /// The package's name, or its directory for an unnamed one.
    pub fn display_name(&self) -> &str {
        self.manifest.name.as_deref().unwrap_or(&self.dir)
    }
}

struct Search<'a> {
    patterns: &'a WorkspacePatterns,
    visited: HashSet<PathBuf>,
    found: Vec<(String, PackageJson)>,
    /// Directories with a `workspaces` field of their own.
    nested: Vec<String>,
}

impl Search<'_> {
    /// Visits the directories under `dir` that a pattern can reach, following symlinks but
    /// never into the same directory twice.
    fn walk(&mut self, dir: &Path, parts: &[String]) -> Result<()> {
        let mut children: Vec<(String, PathBuf)> = std::fs::read_dir(dir)
            .with_context(|| format!("could not read {}", dir.display()))?
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    entry.path(),
                )
            })
            .collect();
        children.sort();

        for (name, path) in children {
            let child_parts = [parts, &[name]].concat();
            let is_reachable = self.patterns.may_contain(&child_parts);
            if !is_reachable || !self.visited.insert(canonical(&path)) {
                continue;
            }
            let child_dir = child_parts.join("/");
            if declared_workspaces(&path).is_some() {
                self.nested.push(child_dir);
                continue;
            }
            let is_package =
                self.patterns.matches(&child_dir) && path.join("package.json").is_file();
            if is_package {
                self.found.push((child_dir, read_manifest(&path)?));
            }
            self.walk(&path, &child_parts)?;
        }
        Ok(())
    }
}

/// Whether a pattern matches `dir` or names a directory inside it.
fn is_wanted(patterns: &WorkspacePatterns, dir: &str) -> bool {
    patterns.matches(dir)
        || patterns
            .literal_dirs()
            .any(|literal| Path::new(literal).starts_with(dir))
}

fn read_manifest(dir: &Path) -> Result<PackageJson> {
    let path = dir.join("package.json");
    if !path.is_file() {
        return Err(PackageError::NoPackageJson.into());
    }
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("could not read {}", path.display()))?;
    serde_json::from_str(&content).with_context(|| format!("failed to parse {}", path.display()))
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn index_names(packages: &BTreeMap<String, WorkspacePackage>) -> Result<HashMap<String, String>> {
    let mut by_name: HashMap<String, String> = HashMap::new();
    for package in packages.values() {
        let Some(name) = &package.manifest.name else {
            continue;
        };
        if let Some(first) = by_name.get(name) {
            return Err(WorkspaceError::DuplicateName {
                name: name.clone(),
                first: first.clone(),
                second: package.dir.clone(),
            }
            .into());
        }
        by_name.insert(name.clone(), package.dir.clone());
    }
    Ok(by_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    fn write_manifest(root: &TempDir, dir: &str, manifest: Value) {
        let path = root.path().join(dir);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("package.json"), manifest.to_string()).unwrap();
    }

    fn dirs(workspace: &Workspace) -> Vec<&str> {
        workspace.packages.keys().map(String::as_str).collect()
    }

    #[test]
    fn test_a_project_without_workspaces_is_a_workspace_of_one() {
        let root = tempfile::tempdir().unwrap();
        write_manifest(&root, ".", json!({ "name": "app" }));
        write_manifest(&root, "packages/ui", json!({ "name": "ui" }));

        let workspace = Workspace::discover(root.path()).unwrap();

        assert_eq!(dirs(&workspace), ["."]);
        assert!(workspace.by_name("app").is_some());
        assert!(workspace.by_name("ui").is_none());
    }

    #[test]
    fn test_finds_packages_matching_the_globs() {
        let root = tempfile::tempdir().unwrap();
        write_manifest(
            &root,
            ".",
            json!({ "name": "repo", "workspaces": ["apps/*", "packages/**", "!packages/legacy"] }),
        );
        write_manifest(&root, "apps/web", json!({ "name": "web" }));
        write_manifest(&root, "apps/web/e2e", json!({ "name": "web-e2e" }));
        write_manifest(&root, "packages/ui", json!({ "name": "@acme/ui" }));
        write_manifest(&root, "packages/ui/icons", json!({ "name": "@acme/icons" }));
        write_manifest(&root, "packages/legacy", json!({ "name": "legacy" }));
        write_manifest(
            &root,
            "packages/ui/node_modules/react",
            json!({ "name": "react" }),
        );
        write_manifest(&root, "packages/.cache/x", json!({ "name": "x" }));
        write_manifest(&root, "docs", json!({ "name": "docs" }));
        std::fs::create_dir_all(root.path().join("apps/empty")).unwrap();

        let workspace = Workspace::discover(root.path()).unwrap();

        assert_eq!(
            dirs(&workspace),
            [".", "apps/web", "packages/ui", "packages/ui/icons"]
        );
        assert_eq!(workspace.by_name("@acme/ui").unwrap().dir, "packages/ui");
        assert!(workspace.warnings.is_empty());
    }

    #[test]
    fn test_warns_about_a_named_directory_without_a_package() {
        let root = tempfile::tempdir().unwrap();
        write_manifest(
            &root,
            ".",
            json!({ "workspaces": ["tools/cli", "packages/*"] }),
        );
        std::fs::create_dir_all(root.path().join("tools/cli")).unwrap();

        let workspace = Workspace::discover(root.path()).unwrap();

        assert_eq!(
            workspace.warnings,
            [
                "workspaces pattern \"tools/cli\" matches no package: tools/cli/package.json is missing"
            ]
        );
    }

    #[test]
    fn test_warns_about_a_workspaces_field_that_is_not_an_array() {
        let expected = "ignoring \"workspaces\" in package.json: it must be an array of patterns, like [\"packages/*\"]";
        for (field, warnings) in [
            (json!("packages/*"), vec![expected]),
            (json!({ "packages": "packages/*" }), vec![expected]),
            (json!({ "nohoist": ["react"] }), vec![]),
            (json!(["packages/*"]), vec![]),
        ] {
            let root = tempfile::tempdir().unwrap();
            write_manifest(&root, ".", json!({ "workspaces": field }));

            let workspace = Workspace::discover(root.path()).unwrap();

            assert_eq!(workspace.warnings, warnings, "{field}");
        }
    }

    #[test]
    fn test_duplicate_names_are_an_error() {
        let root = tempfile::tempdir().unwrap();
        write_manifest(
            &root,
            ".",
            json!({ "workspaces": ["apps/*", "packages/*"] }),
        );
        write_manifest(&root, "apps/ui", json!({ "name": "ui" }));
        write_manifest(&root, "packages/ui", json!({ "name": "ui" }));

        let error = Workspace::discover(root.path()).unwrap_err();

        assert_eq!(
            error.to_string(),
            "two workspace packages are named ui: apps/ui and packages/ui"
        );
    }

    #[test]
    fn test_unnamed_packages_are_kept_by_directory() {
        let root = tempfile::tempdir().unwrap();
        write_manifest(&root, ".", json!({ "workspaces": ["packages/*"] }));
        write_manifest(&root, "packages/scratch", json!({ "private": true }));

        let workspace = Workspace::discover(root.path()).unwrap();

        let scratch = &workspace.packages["packages/scratch"];
        assert_eq!(scratch.display_name(), "packages/scratch");
        assert_eq!(
            workspace.dir_of(scratch),
            root.path().join("packages/scratch")
        );
    }

    #[test]
    fn test_a_broken_member_manifest_names_its_path() {
        let root = tempfile::tempdir().unwrap();
        write_manifest(&root, ".", json!({ "workspaces": ["packages/*"] }));
        std::fs::create_dir_all(root.path().join("packages/bad")).unwrap();
        std::fs::write(root.path().join("packages/bad/package.json"), "{").unwrap();

        let error = Workspace::discover(root.path()).unwrap_err();

        assert!(error.to_string().starts_with("failed to parse "));
        assert!(error.to_string().ends_with("package.json"));
    }

    #[test]
    fn test_containing_picks_the_deepest_package() {
        let root = tempfile::tempdir().unwrap();
        write_manifest(&root, ".", json!({ "workspaces": ["packages/**"] }));
        write_manifest(&root, "packages/ui", json!({ "name": "ui" }));
        write_manifest(&root, "packages/ui/icons", json!({ "name": "icons" }));
        let workspace = Workspace::discover(root.path()).unwrap();

        let dir_containing = |path: &str| {
            workspace
                .containing(&root.path().join(path))
                .map(|package| package.dir.clone())
        };

        assert_eq!(
            dir_containing("packages/ui/src/button.tsx").unwrap(),
            "packages/ui"
        );
        assert_eq!(
            dir_containing("packages/ui/icons/x.svg").unwrap(),
            "packages/ui/icons"
        );
        assert_eq!(dir_containing("README.md").unwrap(), ".");
        assert_eq!(dir_containing("").unwrap(), ".");
        assert!(workspace.containing(Path::new("/elsewhere")).is_none());
    }

    #[test]
    fn test_skips_a_nested_workspace_and_its_packages() {
        let root = tempfile::tempdir().unwrap();
        write_manifest(&root, ".", json!({ "workspaces": ["packages/**"] }));
        write_manifest(&root, "packages/inner", json!({ "workspaces": ["libs/*"] }));
        write_manifest(&root, "packages/inner/libs/x", json!({ "name": "x" }));

        let workspace = Workspace::discover(root.path()).unwrap();

        assert_eq!(dirs(&workspace), ["."]);
        assert_eq!(workspace.warnings.len(), 1);
        assert!(workspace.warnings[0].contains("packages/inner is its own workspace"));
    }

    #[test]
    fn test_a_literal_pattern_naming_a_nested_workspace_warns_once() {
        let root = tempfile::tempdir().unwrap();
        write_manifest(&root, ".", json!({ "workspaces": ["tools/cli"] }));
        write_manifest(&root, "tools/cli", json!({ "workspaces": [] }));

        let workspace = Workspace::discover(root.path()).unwrap();

        assert_eq!(dirs(&workspace), ["."]);
        assert_eq!(workspace.warnings.len(), 1);
        assert!(workspace.warnings[0].contains("tools/cli is its own workspace"));
    }

    #[test]
    fn test_a_literal_pattern_inside_a_nested_workspace_names_that_workspace() {
        let root = tempfile::tempdir().unwrap();
        write_manifest(&root, ".", json!({ "workspaces": ["tools/cli/libs/x"] }));
        write_manifest(&root, "tools/cli", json!({ "workspaces": ["libs/*"] }));
        write_manifest(&root, "tools/cli/libs/x", json!({ "name": "x" }));

        let workspace = Workspace::discover(root.path()).unwrap();

        assert_eq!(dirs(&workspace), ["."]);
        assert_eq!(workspace.warnings.len(), 1);
        assert!(workspace.warnings[0].contains("tools/cli is its own workspace"));
    }

    #[cfg(unix)]
    #[test]
    fn test_follows_symlinks_without_looping() {
        let root = tempfile::tempdir().unwrap();
        write_manifest(&root, ".", json!({ "workspaces": ["packages/**"] }));
        write_manifest(&root, "packages/ui", json!({ "name": "ui" }));
        std::os::unix::fs::symlink(
            root.path().join("packages"),
            root.path().join("packages/ui/loop"),
        )
        .unwrap();
        let shared = tempfile::tempdir().unwrap();
        write_manifest(&shared, "lib", json!({ "name": "shared-lib" }));
        std::os::unix::fs::symlink(shared.path().join("lib"), root.path().join("packages/lib"))
            .unwrap();

        let workspace = Workspace::discover(root.path()).unwrap();

        assert_eq!(dirs(&workspace), [".", "packages/lib", "packages/ui"]);
    }
}
