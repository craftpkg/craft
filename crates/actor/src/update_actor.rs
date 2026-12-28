use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use contract::{Actor, Context, LockfileError, Pipeline, Result, UpdateHint};
use lockfile::Lockfile;
use package::{DependencySpec, InstallPackage, ProjectManifest, VersionRequirement, validate_name};
use pipeline::{InstallPipe, LinkerPipe};
use resolver::{ArtifactSource, Edge, ResolvedArtifact};

use crate::active_workspace::ActiveWorkspace;
use crate::install_actor::manifest_packages;
use crate::lock_state::{InstallMode, save_lockfile, save_manifest_and_lockfile};
use crate::outdated_actor::with_requirement;
use crate::scripts::{run_install_scripts, script_policy};
use crate::summary::{report_changes, report_installed};

#[derive(Debug)]
pub struct UpdatePayload {
    /// The direct dependencies to update; all of them when empty.
    pub packages: Vec<String>,
    /// Move to the `latest` tag and rewrite the specifier, instead of staying within it.
    pub latest: bool,
}

/// Re-resolves dependencies without their locked versions: within their specifiers, or to
/// `latest` with the specifier rewritten in the same style. Links to other packages of the
/// workspace stay as they are. Without names, a tarball of another member may get new contents too:
/// one that craft.lock refuses would fail the update of any member.
pub struct UpdateActor {
    context: Context,
    payload: UpdatePayload,
}

impl Actor<UpdatePayload> for UpdateActor {
    fn with(context: Context, payload: UpdatePayload) -> Self {
        Self { context, payload }
    }

    async fn run(&self) -> Result<()> {
        let started = Instant::now();
        for name in &self.payload.packages {
            validate_name(name)?;
        }
        let package_json_path = self.context.project_package_json();
        let active = ActiveWorkspace::load(&self.context)?;
        active.warn_about_ignored_npmrc(&self.context);
        active.warn_about_ignored_trust(&self.context);
        let mut manifest = ProjectManifest::open(&package_json_path).await?;
        let lockfile = Lockfile::load(&self.context.root).await?;
        let declared = manifest_packages(active.target_manifest()?);

        let unknown: Vec<&String> = self
            .payload
            .packages
            .iter()
            .filter(|name| !declared.iter().any(|package| &package.name == *name))
            .collect();
        if let Some(name) = unknown.first() {
            anyhow::bail!("{name} is not a dependency of this project");
        }
        let links = member_links(&active, &declared)?;
        for name in &self.payload.packages {
            if let Some(dir) = links.get(name) {
                self.context.reporter.line(format!(
                    "{name} is a workspace package ({dir}), so there is nothing to update"
                ));
            }
        }

        let mut importers = active.requests(lockfile.as_ref(), false);
        for importer in &mut importers {
            if importer.id == active.target {
                let packages = std::mem::take(&mut importer.packages);
                importer.packages = packages
                    .into_iter()
                    .map(|package| {
                        if links.contains_key(&package.name) {
                            package
                        } else {
                            self.request(package)
                        }
                    })
                    .collect();
            }
        }
        let updates_everything = self.payload.packages.is_empty();
        let refreshed = lockfile
            .as_ref()
            .filter(|_| updates_everything)
            .map_or_else(BTreeSet::new, |lockfile| {
                lockfile.reachable_from(&active.target)
            });
        let mut pipe = InstallPipe::new(&self.context, &active.workspace, importers)
            .with_lockfile(lockfile.as_ref(), &refreshed);
        if updates_everything {
            pipe = pipe.accepting_new_tarballs();
        }
        let graph = pipe
            .into_graph()
            .await
            .map_err(suggest_updating_everything)?;
        LinkerPipe::new(&self.context, graph.clone()).run().await?;
        let policy = script_policy(active.root_manifest()?, false);
        run_install_scripts(&self.context, graph.clone(), &active, &policy, false).await?;

        let mut specifiers = active.specifiers();
        let mut is_manifest_changed = false;
        if self.payload.latest {
            let dependencies: &[Edge] = graph
                .importers
                .get(&active.target)
                .map_or(&[], |project| &project.dependencies);
            let target_specifiers = specifiers.entry(active.target.clone()).or_default();
            for package in declared
                .iter()
                .filter(|package| self.is_target(&package.name))
            {
                let resolved = dependencies
                    .iter()
                    .find(|edge| edge.name == package.name)
                    .and_then(|edge| edge.target.package());
                let Some(node_id) = resolved else {
                    continue;
                };
                let Some(old_spec) = &package.version else {
                    continue;
                };
                let artifact = &graph.node(node_id)?.artifact;
                let Some(spec) = rewritten_spec(&package.name, old_spec, artifact) else {
                    continue;
                };
                let spec = active.registry_spec(&package.name, spec)?;
                is_manifest_changed |= &spec != old_spec;
                manifest.set_dependency(package.section(), &package.name, &spec);
                target_specifiers.insert(package.name.clone(), spec);
            }
        }

        let mode = InstallMode {
            workspace: &active.workspace,
            policy: &policy,
            production: false,
            refits_peers: false,
            kept_dev: Vec::new(),
        };
        let installed_lockfile = if is_manifest_changed {
            save_manifest_and_lockfile(&self.context, &manifest, &graph, &specifiers, &mode).await?
        } else {
            save_lockfile(&self.context, &graph, &specifiers, &mode).await?
        };
        report_changes(&self.context, lockfile.as_ref(), &installed_lockfile);
        report_installed(&self.context, &graph, started);
        Ok(())
    }
}

impl UpdateActor {
    fn is_target(&self, name: &str) -> bool {
        self.payload.packages.is_empty()
            || self.payload.packages.iter().any(|target| target == name)
    }

    /// Targets resolve without the lockfile (to `latest` with `--latest`); the rest keep their
    /// locked versions.
    fn request(&self, package: InstallPackage) -> InstallPackage {
        if !self.is_target(&package.name) {
            return package;
        }
        let is_registry_dependency =
            DependencySpec::parse(&package.name, package.version.as_deref())
                .is_ok_and(|spec| spec.registry_target().is_some());
        let moves_to_latest = self.payload.latest && is_registry_dependency;
        let spec = match (&package.version, moves_to_latest) {
            (Some(spec), true) => Some(with_requirement(spec, "latest")),
            (spec, _) => spec.clone(),
        };
        InstallPackage {
            version: spec,
            ..package
        }
        .without_lock()
    }
}

/// Names lead from one refused tarball to the next, and the members back to each other.
fn suggest_updating_everything(mut error: anyhow::Error) -> anyhow::Error {
    let hint = error
        .downcast_mut()
        .and_then(LockfileError::update_hint_mut);
    if let Some(hint) = hint {
        *hint = UpdateHint::everything();
    }
    error
}

/// The `declared` dependencies of the target that link to a member, with its directory. One with
/// a `workspace:` spec that no member meets is left for the install to report.
fn member_links(
    active: &ActiveWorkspace,
    declared: &[InstallPackage],
) -> Result<BTreeMap<String, String>> {
    let target = active.target_package()?;
    let links = declared.iter().filter_map(|package| {
        let spec = package.version.as_deref()?;
        let member = active
            .workspace
            .local_target(target, &package.name, spec)
            .ok()??;
        Some((package.name.clone(), member.dir.clone()))
    });
    Ok(links.collect())
}

/// The new specifier for a dependency moved to `artifact`, in the old one's style: exact stays
/// exact, `~` stays `~`, anything else becomes `^`; aliases keep their `npm:` target.
fn rewritten_spec(name: &str, old_spec: &str, artifact: &ResolvedArtifact) -> Option<String> {
    let is_registry_package = matches!(artifact.source, ArtifactSource::Registry { .. });
    if !is_registry_package {
        return None;
    }
    let requirement = DependencySpec::parse(name, Some(old_spec))
        .ok()?
        .registry_target()
        .map(|(_, requirement)| requirement.clone())?;
    let range_text = old_spec.rsplit('@').next().unwrap_or(old_spec);
    let version = &artifact.version;
    let range = match requirement {
        VersionRequirement::Exact(_) => version.clone(),
        _ if range_text.trim_start().starts_with('~') => format!("~{version}"),
        _ => format!("^{version}"),
    };
    Some(with_requirement(old_spec, &range))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn artifact(name: &str, version: &str) -> ResolvedArtifact {
        ResolvedArtifact {
            name: name.to_string(),
            version: version.to_string(),
            source: ArtifactSource::Registry {
                tarball_url: String::new(),
            },
            integrity: None,
            package: None,
            platform: Default::default(),
        }
    }

    #[test]
    fn test_rewritten_specs_keep_their_style() {
        let react = artifact("react", "19.2.0");
        assert_eq!(
            rewritten_spec("react", "^18.0.0", &react).as_deref(),
            Some("^19.2.0")
        );
        assert_eq!(
            rewritten_spec("react", "~18.3.0", &react).as_deref(),
            Some("~19.2.0")
        );
        assert_eq!(
            rewritten_spec("react", "18.3.1", &react).as_deref(),
            Some("19.2.0")
        );
        assert_eq!(
            rewritten_spec("react", ">=18 <19", &react).as_deref(),
            Some("^19.2.0")
        );

        let width = artifact("string-width", "7.2.0");
        assert_eq!(
            rewritten_spec("sw", "npm:string-width@^4.2.0", &width).as_deref(),
            Some("npm:string-width@^7.2.0")
        );
    }
}
