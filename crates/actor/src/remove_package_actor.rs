use std::path::{Path, PathBuf};

use contract::{Actor, Context, Result};
use lockfile::{Importer, Lockfile};
use package::{DependencySection, PackageJson, ProjectManifest, validate_name};
use pipeline::{forget_installed_state, package_bins, prune_node_modules};

use crate::active_workspace::ActiveWorkspace;
use crate::lock_state::{
    InstallMode, is_marked_installed, lock_differences, mark_installed, save_both,
};
use crate::scripts::script_policy;
use crate::summary::report_changes;

#[derive(Debug)]
pub struct RemoveActorPayload {
    pub packages: Vec<String>,
}

pub struct RemovePackageActor {
    context: Context,
    payload: RemoveActorPayload,
}

impl Actor<RemoveActorPayload> for RemovePackageActor {
    fn with(context: Context, payload: RemoveActorPayload) -> Self {
        Self { context, payload }
    }

    /// Works from what is installed, without resolving, so it needs no network.
    async fn run(&self) -> Result<()> {
        for name in &self.payload.packages {
            validate_name(name)?;
        }
        let root_node_modules = self.context.root_node_modules();
        let has_package_json = self.context.root.join("package.json").exists();
        if !has_package_json {
            forget_installed_state(&root_node_modules).await?;
            self.clean_node_modules(std::slice::from_ref(&root_node_modules))
                .await?;
            return Ok(());
        }

        let active = ActiveWorkspace::load(&self.context)?;
        let mut manifest = ProjectManifest::open(&self.context.project_package_json()).await?;
        let lockfile = Lockfile::load(&self.context.root).await?;
        let policy = script_policy(active.root_manifest()?, false);
        let mode = InstallMode {
            policy: &policy,
            production: false,
            kept_dev: Vec::new(),
        };
        let was_current = match &lockfile {
            Some(lockfile) => self.is_current(&active, lockfile, &mode).await,
            None => false,
        };
        let unlisted = self.remove_from_manifest(&mut manifest);
        let is_manifest_changed = unlisted.len() < self.payload.packages.len();

        forget_installed_state(&root_node_modules).await?;
        let removal = self.clean_node_modules(&active.node_modules_dirs()).await?;

        let Some(before) = lockfile else {
            if is_manifest_changed {
                manifest.save().await?;
            }
            return Ok(());
        };
        let mut after = before.clone();
        for package_name in &self.payload.packages {
            after.remove_dependency(&active.target, package_name);
        }
        if is_manifest_changed {
            save_both(&self.context, &manifest, &after).await?;
        } else {
            after.save(&self.context.root).await?;
        }

        let removed_unlisted = unlisted.iter().any(|name| removal.packages.contains(name));
        let is_still_current = was_current
            && !removed_unlisted
            && !self.leaves_gaps(&removal, &after, &active.target).await;
        if is_still_current {
            mark_installed(&self.context, &after, &mode).await?;
        }
        report_changes(&self.context, Some(&before), &after);
        Ok(())
    }
}

/// What was taken out of `node_modules`.
#[derive(Default)]
struct Removal {
    packages: Vec<String>,
    bins: Vec<String>,
    /// Names that nothing is hoisted under any more.
    unhoisted: Vec<String>,
    /// Whether a folder that held links to other packages too had to be replaced.
    replaced_folder: bool,
}

impl RemovePackageActor {
    /// Whether `node_modules` is what the package.json files and craft.lock describe.
    async fn is_current(
        &self,
        active: &ActiveWorkspace,
        lockfile: &Lockfile,
        mode: &InstallMode<'_>,
    ) -> bool {
        let is_lockfile_current = lock_differences(lockfile, &active.workspace)
            .is_ok_and(|differences| differences.is_empty());
        is_lockfile_current
            && is_marked_installed(&self.context, lockfile, &active.workspace, mode).await
    }

    /// Drops the packages from every section, returning those that weren't in any.
    fn remove_from_manifest(&self, manifest: &mut ProjectManifest) -> Vec<String> {
        let mut unlisted = Vec::new();
        for package_name in &self.payload.packages {
            let mut was_listed = false;
            for section in DependencySection::ALL {
                if manifest.remove_dependency(section, package_name) {
                    debug::info!("Removed {} from {}", package_name, section.key());
                    was_listed = true;
                }
            }
            if !was_listed {
                self.context.reporter.warn(format!(
                    "{package_name} is not a dependency of this project"
                ));
                unlisted.push(package_name.clone());
            }
        }
        unlisted
    }

    /// Removes the packages from the project's own `node_modules`, then what none of `importers`,
    /// the `node_modules` of every package, uses any more.
    async fn clean_node_modules(&self, importers: &[PathBuf]) -> Result<Removal> {
        let node_modules = self.context.project_node_modules();
        let mut removal = Removal::default();
        if is_shared(&node_modules, importers) {
            removal.replaced_folder = true;
            if node_modules.is_symlink() {
                fsutil::remove_entry(&node_modules).await?;
            }
        }

        for package_name in &self.payload.packages {
            for bin_name in remove_bins(&node_modules, package_name).await? {
                debug::info!("Removed bin {} of {}", bin_name, package_name);
                removal.bins.push(bin_name);
            }

            removal.replaced_folder |= make_scope_real(&node_modules, package_name).await?;
            if fsutil::remove_entry(&node_modules.join(package_name)).await? {
                debug::info!("Removed {} from node_modules", package_name);
                removal.packages.push(package_name.clone());
            } else {
                debug::warning!("Package {} not found in node_modules", package_name);
            }
        }
        removal.unhoisted =
            prune_node_modules(&self.context.root_node_modules(), importers).await?;
        Ok(removal)
    }

    /// Whether an install would put something back: a link in a folder that was replaced, a
    /// package hoisted under the name of a removed one, or a bin that two packages declare.
    async fn leaves_gaps(&self, removal: &Removal, lockfile: &Lockfile, target: &str) -> bool {
        let has_link_gap = removal.replaced_folder
            || removal
                .unhoisted
                .iter()
                .any(|name| is_needed_by_a_package(lockfile, name));
        if has_link_gap {
            return true;
        }

        let node_modules = self.context.project_node_modules();
        for name in lockfile.importer(target).into_iter().flat_map(direct_names) {
            let package_dir = node_modules.join(name);
            let Ok(manifest) = PackageJson::from_file(&package_dir.join("package.json")).await
            else {
                continue;
            };
            let bins = package_bins(
                manifest.name.as_deref().unwrap_or(name),
                &manifest,
                &package_dir,
            );
            if removal.bins.iter().any(|bin| bins.contains_key(bin)) {
                return true;
            }
        }
        false
    }
}

/// Whether another of `importers` is the same folder as `node_modules`, through a symlink.
fn is_shared(node_modules: &Path, importers: &[PathBuf]) -> bool {
    let Ok(real) = std::fs::canonicalize(node_modules) else {
        return false;
    };
    importers
        .iter()
        .filter(|other| *other != node_modules)
        .any(|other| std::fs::canonicalize(other).is_ok_and(|other| other == real))
}

fn is_needed_by_a_package(lockfile: &Lockfile, name: &str) -> bool {
    lockfile.packages.values().any(|package| {
        let sections = [
            &package.dependencies,
            &package.peer_dependencies,
            &package.optional_dependencies,
        ];
        sections.iter().any(|section| section.contains_key(name))
    })
}

fn direct_names(importer: &Importer) -> impl Iterator<Item = &String> {
    importer
        .dependencies
        .keys()
        .chain(importer.dev_dependencies.keys())
        .chain(importer.optional_dependencies.keys())
}

/// Replaces the package's `@scope` directory when it is a symlink, whose target isn't craft's to
/// delete from. Returns whether it did.
async fn make_scope_real(node_modules: &Path, package_name: &str) -> Result<bool> {
    let Some((scope, _)) = package_name.split_once('/') else {
        return Ok(false);
    };
    let scope_dir = node_modules.join(scope);
    let is_symlink = scope_dir.is_symlink();
    if is_symlink {
        fsutil::ensure_real_dir(&scope_dir).await?;
    }
    Ok(is_symlink)
}

/// Removes the `.bin` entries that run something inside the package, returning their names.
async fn remove_bins(node_modules: &Path, package_name: &str) -> Result<Vec<String>> {
    let bin_dir = node_modules.join(".bin");
    let package_dir = node_modules.join(package_name);
    if bin_dir.is_symlink() {
        return Ok(Vec::new());
    }

    let mut removed = Vec::new();
    for name in fsutil::bin_names(&bin_dir).await? {
        let link = bin_dir.join(&name);
        let is_package_bin = fsutil::bin_target(&link)
            .await
            .is_some_and(|target| target.starts_with(&package_dir));
        if is_package_bin {
            fsutil::remove_bin(&link).await?;
            removed.push(name);
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::fs;

    #[tokio::test]
    async fn test_remove_package_actor_removes_from_node_modules() {
        let temp_dir = tempfile::tempdir().unwrap();

        // Create node_modules/test-package as a directory
        let node_modules = temp_dir.path().join("node_modules");
        fs::create_dir_all(&node_modules).await.unwrap();

        let test_package = node_modules.join("test-package");
        fs::create_dir(&test_package).await.unwrap();

        let payload = RemoveActorPayload {
            packages: vec!["test-package".to_string()],
        };

        let actor = RemovePackageActor::with(temp_context(&temp_dir), payload);
        let result = actor.run().await;

        assert!(result.is_ok());
        assert!(!test_package.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_removes_only_the_bins_of_the_removed_package() {
        let temp_dir = tempfile::tempdir().unwrap();
        let node_modules = temp_dir.path().join("node_modules");
        let bin_dir = node_modules.join(".bin");
        fs::create_dir_all(&bin_dir).await.unwrap();
        fs::symlink("../cowsay/cli.js", bin_dir.join("cowsay"))
            .await
            .unwrap();
        fs::symlink(
            node_modules.join("@scope/cow/say.js"),
            bin_dir.join("cowthink"),
        )
        .await
        .unwrap();
        fs::symlink("../cowsay-extra/cli.js", bin_dir.join("extra"))
            .await
            .unwrap();
        fs::symlink("../@scope/cow/say.js", bin_dir.join("scoped"))
            .await
            .unwrap();

        let mut removed = remove_bins(&node_modules, "cowsay").await.unwrap();
        removed.extend(remove_bins(&node_modules, "@scope/cow").await.unwrap());
        removed.sort();

        assert_eq!(removed, ["cowsay", "cowthink", "scoped"]);
        assert!(fs::symlink_metadata(bin_dir.join("extra")).await.is_ok());
    }

    #[tokio::test]
    async fn test_remove_package_actor_updates_package_json() {
        let temp_dir = tempfile::tempdir().unwrap();

        // Create package.json with dependencies
        let package_json = r#"{
  "name": "test-project",
  "version": "1.0.0",
  "dependencies": {
    "react": "^19.0.0",
    "lodash": "^4.17.21"
  },
  "devDependencies": {
    "typescript": "^5.0.0"
  }
}"#;
        fs::write(temp_dir.path().join("package.json"), package_json)
            .await
            .unwrap();

        let payload = RemoveActorPayload {
            packages: vec!["react".to_string(), "typescript".to_string()],
        };

        let actor = RemovePackageActor::with(temp_context(&temp_dir), payload);
        let result = actor.run().await;

        assert!(result.is_ok());

        // Read updated package.json
        let content = fs::read_to_string(temp_dir.path().join("package.json"))
            .await
            .unwrap();
        let package_json: serde_json::Value = serde_json::from_str(&content).unwrap();

        // Verify react was removed from dependencies
        let deps = package_json["dependencies"].as_object().unwrap();
        assert!(!deps.contains_key("react"));
        assert!(deps.contains_key("lodash"));

        // Verify the emptied devDependencies section was removed
        assert!(package_json.get("devDependencies").is_none());
    }

    #[tokio::test]
    async fn test_remove_package_actor_handles_missing_package() {
        let temp_dir = tempfile::tempdir().unwrap();

        let node_modules = temp_dir.path().join("node_modules");
        fs::create_dir_all(&node_modules).await.unwrap();

        let payload = RemoveActorPayload {
            packages: vec!["nonexistent-package".to_string()],
        };

        let actor = RemovePackageActor::with(temp_context(&temp_dir), payload);
        let result = actor.run().await;

        // Should succeed even if package doesn't exist
        assert!(result.is_ok());
    }

    #[test]
    fn test_remove_actor_payload_creation() {
        let payload = RemoveActorPayload {
            packages: vec!["test".to_string()],
        };

        assert_eq!(payload.packages.len(), 1);
    }

    fn temp_context(temp_dir: &tempfile::TempDir) -> Context {
        Context::new(
            temp_dir.path().to_path_buf(),
            temp_dir.path().join(".craft"),
            false,
        )
    }
}
