use std::path::Path;

use contract::{Result, SpecError, WorkspaceError};
use node_semver::{Range, Version};

use super::discover::{Workspace, WorkspacePackage};
use crate::DependencySpec;
use crate::dependency_spec::split_name_and_spec;

impl Workspace {
    /// The member `name: spec` in `from` links to; `None` means it comes from elsewhere.
    pub fn local_target(
        &self,
        from: &WorkspacePackage,
        name: &str,
        spec: &str,
    ) -> Result<Option<&WorkspacePackage>> {
        match DependencySpec::parse(name, Some(spec)) {
            Ok(DependencySpec::Workspace {
                spec: workspace_spec,
                ..
            }) => {
                let dependency = format!("{name}@{spec}");
                self.workspace_target(from, name, &workspace_spec, dependency)
                    .map(Some)
            }
            Ok(DependencySpec::Registry { requirement, .. }) => Ok(self
                .by_name(name)
                .filter(|target| target.dir != from.dir)
                .filter(|target| {
                    local_version(target).is_some_and(|version| requirement.matches(&version))
                })),
            _ => Ok(None),
        }
    }

    /// The member whose directory is `path`, relative to `from`'s.
    pub(super) fn member_at(
        &self,
        from: &WorkspacePackage,
        path: &str,
    ) -> Option<&WorkspacePackage> {
        let wanted = fsutil::normalize_lexically(&self.dir_of(from).join(Path::new(path)));
        self.packages
            .values()
            .find(|package| fsutil::normalize_lexically(&self.dir_of(package)) == wanted)
    }

    /// `workspace_spec` is what follows `workspace:`: a range, `<name>@<range>`, or a path.
    fn workspace_target(
        &self,
        from: &WorkspacePackage,
        name: &str,
        workspace_spec: &str,
        dependency: String,
    ) -> Result<&WorkspacePackage> {
        let is_path = workspace_spec.starts_with('.') || workspace_spec.starts_with('/');
        let is_alias = !is_path && workspace_spec.contains('@');
        let (target, range) = if is_path {
            (self.member_at(from, workspace_spec), "*")
        } else if is_alias {
            let (alias_target, range) = split_name_and_spec(workspace_spec);
            (self.by_name(alias_target), range.unwrap_or("*"))
        } else {
            (self.by_name(name), workspace_spec)
        };

        let Some(target) = target else {
            return Err(WorkspaceError::NotAMember { dependency }.into());
        };
        if target.dir == from.dir {
            return Err(WorkspaceError::SelfDependency { dependency }.into());
        }

        if matches!(range, "" | "*" | "^" | "~") {
            return Ok(target);
        }
        let Ok(range) = Range::parse(range) else {
            return Err(SpecError::Invalid { dependency }.into());
        };
        let is_satisfied = local_version(target).is_some_and(|version| range.satisfies(&version));
        if !is_satisfied {
            return Err(WorkspaceError::VersionMismatch {
                dependency,
                dir: target.dir.clone(),
                version: target
                    .manifest
                    .version
                    .clone()
                    .unwrap_or_else(|| "no version".to_string()),
            }
            .into());
        }
        Ok(target)
    }
}

fn local_version(package: &WorkspacePackage) -> Option<Version> {
    Version::parse(package.manifest.version.as_deref()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    fn workspace() -> (TempDir, Workspace) {
        let packages: [(&str, Value); 4] = [
            (
                ".",
                json!({ "name": "repo", "workspaces": ["apps/*", "packages/*"] }),
            ),
            (
                "packages/ui",
                json!({ "name": "@acme/ui", "version": "1.4.0" }),
            ),
            ("packages/bare", json!({ "name": "bare" })),
            ("apps/web", json!({ "name": "web", "version": "1.0.0" })),
        ];
        let root = tempfile::tempdir().unwrap();
        for (dir, manifest) in packages {
            let path = root.path().join(dir);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("package.json"), manifest.to_string()).unwrap();
        }
        let workspace = Workspace::discover(root.path()).unwrap();
        (root, workspace)
    }

    fn target_from_web(name: &str, spec: &str) -> Result<Option<String>> {
        let (_root, workspace) = workspace();
        let web = &workspace.packages["apps/web"];
        let target = workspace.local_target(web, name, spec)?;
        Ok(target.map(|package| package.dir.clone()))
    }

    fn assert_links(cases: &[(&str, &str, Option<&str>)]) {
        for (name, spec, expected) in cases {
            let target = target_from_web(name, spec).unwrap();
            assert_eq!(target.as_deref(), *expected, "{name}@{spec}");
        }
    }

    fn error_for(name: &str, spec: &str) -> String {
        target_from_web(name, spec).unwrap_err().to_string()
    }

    #[test]
    fn test_workspace_specs_link_members() {
        let ui = Some("packages/ui");
        assert_links(&[
            ("@acme/ui", "workspace:*", ui),
            ("@acme/ui", "workspace:^", ui),
            ("@acme/ui", "workspace:~", ui),
            ("@acme/ui", "workspace:^1.2.0", ui),
            ("ui", "workspace:@acme/ui@*", ui),
            ("@acme/ui", "workspace:../../packages/ui", ui),
            ("bare", "workspace:^", Some("packages/bare")),
        ]);
    }

    #[test]
    fn test_plain_ranges_link_when_the_local_version_satisfies_them() {
        assert_links(&[
            ("@acme/ui", "^1.0.0", Some("packages/ui")),
            ("@acme/ui", "^2.0.0", None),
            ("@acme/ui", "latest", None),
            ("web", "*", None),
            ("bare", "*", None),
        ]);
    }

    #[test]
    fn test_other_specs_never_link() {
        assert_links(&[
            ("@acme/ui", "npm:other@1", None),
            ("@acme/ui", "npm:@acme/ui@^1.0.0", None),
            ("@acme/ui", "file:../../packages/ui", None),
            ("@acme/ui", "link:../../packages/ui", None),
        ]);
    }

    #[test]
    fn test_an_unmet_workspace_range_names_both_versions() {
        assert_eq!(
            error_for("@acme/ui", "workspace:^2.0.0"),
            "@acme/ui@workspace:^2.0.0 doesn't match packages/ui (1.4.0)"
        );
        assert_eq!(
            error_for("bare", "workspace:^1.0.0"),
            "bare@workspace:^1.0.0 doesn't match packages/bare (no version)"
        );
    }

    #[test]
    fn test_workspace_specs_never_fall_back_to_the_registry() {
        for (name, spec) in [
            ("@acme/missing", "workspace:*"),
            ("@acme/ui", "workspace:../../packages"),
        ] {
            assert_eq!(
                error_for(name, spec),
                format!("{name}@{spec} is not a package in this workspace")
            );
        }
    }

    #[test]
    fn test_a_package_cannot_depend_on_itself() {
        for spec in ["workspace:*", "workspace:../web"] {
            assert_eq!(
                error_for("web", spec),
                format!("web@{spec} is the package itself")
            );
        }
    }
}
