use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Instant;

use contract::{Actor, Context, LockfileError, Pipeline, Result};
use lockfile::Lockfile;
use package::{InstallPackage, PackageJson};
use pipeline::{InstallPipe, LinkerPipe, installed_part};
use resolver::{has_conflicting_peers, local_tarballs_match};

use crate::active_workspace::ActiveWorkspace;
use crate::lock_state::{
    InstallMode, is_up_to_date, lock_differences, mark_installed, save_lockfile,
};
use crate::scripts::{run_install_scripts, script_policy};
use crate::summary::{report_changes, report_installed};

pub struct InstallActor {
    context: Context,
    options: InstallOptions,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct InstallOptions {
    /// Install from craft.lock without changing it, failing if it is missing or out of date.
    pub frozen_lockfile: bool,
    /// Start from an empty `node_modules`, as `craft ci` does.
    pub clean: bool,
    /// Run no lifecycle scripts at all, the project's own included.
    pub ignore_scripts: bool,
    /// Leave `devDependencies` out, except a member's own peers, keeping craft.lock as it is.
    pub production: bool,
}

impl Actor<InstallOptions> for InstallActor {
    fn with(context: Context, options: InstallOptions) -> Self {
        Self { context, options }
    }

    /// Installs every package of the workspace, wherever in it craft was started.
    async fn run(&self) -> Result<()> {
        let started = Instant::now();
        let active = ActiveWorkspace::load(&self.context)?;
        active.warn_about_ignored_npmrc(&self.context);
        active.warn_about_ignored_trust(&self.context);
        let workspace = &active.workspace;
        let root_manifest = active.root_manifest()?;
        let lockfile = Lockfile::load(&self.context.root).await?;
        let policy = script_policy(root_manifest, self.options.ignore_scripts);
        let kept_dev = if self.options.production {
            active.kept_dev_dependencies()
        } else {
            Vec::new()
        };
        let is_frozen = self.options.frozen_lockfile || self.context.ci;
        let mode = InstallMode {
            workspace,
            policy: &policy,
            production: self.options.production,
            refits_peers: self.options.production && !is_frozen,
            kept_dev,
        };
        let differences = lockfile
            .as_ref()
            .map(|lockfile| lock_differences(lockfile, workspace))
            .transpose()?;
        let matching_lockfile = lockfile
            .as_ref()
            .filter(|_| differences.as_ref().is_some_and(Vec::is_empty));
        if is_frozen {
            ensure_lockfile_matches(differences)?;
        }
        if self.options.clean {
            remove_node_modules(&active.node_modules_dirs()).await?;
        }
        let keeps_lockfile = is_frozen || self.options.production;
        if let Some(lockfile) = matching_lockfile
            && is_up_to_date(&self.context, lockfile, &mode, keeps_lockfile).await
        {
            self.context.reporter.line("Already up to date");
            return Ok(());
        }

        let importers = active.requests(lockfile.as_ref(), self.options.production);
        let kept_part = lockfile
            .as_ref()
            .filter(|_| keeps_lockfile)
            .map(|lockfile| installed_part(lockfile, &importers));
        let mut pipe = InstallPipe::new(&self.context, workspace, importers)
            .with_lockfile(lockfile.as_ref(), &BTreeSet::new());
        if is_frozen {
            pipe = pipe.frozen();
        }
        let graph = pipe.into_graph().await?;
        LinkerPipe::new(&self.context, graph.clone()).run().await?;
        run_install_scripts(&self.context, graph.clone(), &active, &policy, true).await?;

        let installed_lockfile = match lockfile.as_ref().filter(|_| keeps_lockfile) {
            Some(lockfile) => {
                let has_locked_contents = local_tarballs_match(lockfile, &self.context.root).await;
                let is_installed_as_locked = matching_lockfile.is_some()
                    && !kept_part.as_ref().is_some_and(has_conflicting_peers)
                    && has_locked_contents;
                if is_installed_as_locked {
                    mark_installed(&self.context, lockfile, &mode).await?;
                }
                lockfile.clone()
            }
            None => save_lockfile(&self.context, &graph, &active.specifiers(), &mode).await?,
        };
        report_changes(&self.context, lockfile.as_ref(), &installed_lockfile);
        report_installed(&self.context, &graph, started);
        Ok(())
    }
}

/// A frozen install needs a lockfile that already records every dependency as each package.json
/// declares it. `differences` is `None` without a lockfile.
fn ensure_lockfile_matches(differences: Option<Vec<String>>) -> Result<()> {
    let differences = differences.ok_or(LockfileError::Missing)?;
    if differences.is_empty() {
        return Ok(());
    }
    Err(LockfileError::OutOfDate { differences }.into())
}

/// Removes the `node_modules` of every package, or none when one of them can't be removed safely.
async fn remove_node_modules(folders: &[PathBuf]) -> Result<()> {
    for folder in folders {
        fsutil::check_removable(folder)?;
    }
    for folder in folders {
        fsutil::remove_entry(folder).await?;
    }
    Ok(())
}

/// Every dependency, dev dependency and optional dependency the manifest declares, sorted by
/// name so installs are deterministic. An optional entry replaces a regular one of the same
/// name, as in npm.
pub(crate) fn manifest_packages(package_json: &PackageJson) -> Vec<InstallPackage> {
    let sections = [
        (&package_json.dependencies, false),
        (&package_json.dev_dependencies, true),
    ];
    let optional = package_json.optional_dependencies();
    let mut packages: Vec<InstallPackage> = sections
        .into_iter()
        .filter_map(|(section, is_dev)| Some((section.as_ref()?, is_dev)))
        .flat_map(|(section, is_dev)| {
            section.iter().map(move |(name, spec)| {
                InstallPackage::new(name.clone(), Some(spec.clone()), is_dev)
            })
        })
        .filter(|package| !optional.iter().any(|(name, _)| *name == package.name))
        .chain(optional.iter().map(|(name, spec)| {
            InstallPackage::new(name.clone(), Some(spec.clone()), false).optional()
        }))
        .collect();
    packages.sort_by(|a, b| a.name.cmp(&b.name));
    packages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_install_actor_no_package_json() {
        let temp_dir = tempfile::tempdir().unwrap();
        let context = Context::new(
            temp_dir.path().to_path_buf(),
            temp_dir.path().join(".craft"),
            false,
        );

        let actor = InstallActor::with(context, InstallOptions::default());
        let result = actor.run().await;

        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().to_string(),
            "no package.json found; run `craft init` to create one"
        );
    }

    #[test]
    fn test_install_actor_creation() {
        let context = Context::new("/work/app".into(), "/home/me/.craft".into(), false);
        let actor = InstallActor::with(context, InstallOptions::default());
        // Just verify it can be created
        drop(actor);
    }
}
