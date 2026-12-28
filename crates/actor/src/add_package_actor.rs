use anyhow::Context as _;
use contract::{Actor, Context, Pipeline, Result, WorkspaceError};
use lockfile::Lockfile;
use package::{DependencySection, DependencySpec, InstallPackage, ProjectManifest};
use pipeline::{InstallPipe, LinkerPipe};
use resolver::{ArtifactSource, Edge, EdgeTarget, ResolutionGraph, ResolvedArtifact, resolve_path};

use crate::active_workspace::ActiveWorkspace;
use crate::lock_state::{InstallMode, save_manifest_and_lockfile};
use crate::scripts::{run_install_scripts, script_policy};
use crate::summary::{report_changes, report_installed};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Instant;

/// What a member is saved as when it is added without a version.
const MEMBER_SPEC: &str = "workspace:^";
/// Followed by a path only when that starts with a dot; anything else is a name or range.
const WORKSPACE_PREFIX: &str = "workspace:";

#[derive(Debug)]
pub struct AddActorPayload {
    pub packages: Vec<String>,
    pub is_dev: bool,
    pub is_exact: bool,
    pub is_optional: bool,
    /// Saved to `peerDependencies`, and to `devDependencies` so it is installed for development.
    pub is_peer: bool,
    pub ignore_scripts: bool,
    /// The user asked for the workspace root, so adding there needs no warning.
    pub workspace_root: bool,
}

impl std::fmt::Display for AddActorPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.packages.join(" "))
    }
}

pub struct AddPackageActor {
    context: Context,
    payload: AddActorPayload,
}

impl Actor<AddActorPayload> for AddPackageActor {
    fn with(context: Context, payload: AddActorPayload) -> Self {
        Self { context, payload }
    }

    /// Installs the added packages together with everything the project already depends on,
    /// so the result is a complete install that pruning can trust.
    async fn run(&self) -> Result<()> {
        let started = Instant::now();
        let package_json_path = self.context.project_package_json();
        let mut manifest = ProjectManifest::open(&package_json_path).await?;
        let active = ActiveWorkspace::load(&self.context)?;
        active.warn_about_ignored_npmrc(&self.context);
        active.warn_about_ignored_trust(&self.context);

        let lockfile = Lockfile::load(&self.context.root).await?;
        let added: Vec<InstallPackage> = self
            .payload
            .packages
            .iter()
            .map(|literal| self.added_package(&active, literal))
            .collect::<Result<_>>()?;
        let is_root_unasked = active.targets_shared_root() && !self.payload.workspace_root;
        if is_root_unasked {
            self.context.reporter.warn(
                "adding to the workspace root; run this in a package's directory to add it there, or pass -w to add to the root without this warning",
            );
        }
        let mut importers = active.requests(lockfile.as_ref(), false);
        for importer in &mut importers {
            if importer.id == active.target {
                importer
                    .packages
                    .retain(|package| !added.iter().any(|added| added.name == package.name));
                importer.packages.extend(added.iter().cloned());
            }
        }
        let mut graph = InstallPipe::new(&self.context, &active.workspace, importers)
            .with_lockfile(lockfile.as_ref(), &BTreeSet::new())
            .into_graph()
            .await?;
        let project = graph
            .importers
            .get_mut(&active.target)
            .context("the project is missing from the resolution graph")?;
        let added_edges: Vec<Edge> = added
            .iter()
            .filter_map(|package| edge_for(&project.dependencies, package).cloned())
            .collect();
        project.dependencies.retain(|edge| {
            let is_replaced = added_edges.iter().any(|added| added.name == edge.name);
            !is_replaced
        });
        project.dependencies.extend(added_edges.iter().cloned());
        LinkerPipe::new(&self.context, graph.clone()).run().await?;
        let policy = script_policy(active.root_manifest()?, self.payload.ignore_scripts);
        run_install_scripts(&self.context, graph.clone(), &active, &policy, false).await?;

        let mut specifiers = active.specifiers();
        let target_specifiers = specifiers.entry(active.target.clone()).or_default();
        for edge in &added_edges {
            let spec = self.spec_to_save(&active, &graph, edge)?;
            debug::info!("Saving {}@{}", edge.name, spec);
            save_dependency(&mut manifest, self.section(), &edge.name, &spec);
            if self.payload.is_peer {
                manifest.set_dependency(DependencySection::PeerDependencies, &edge.name, &spec);
            }
            target_specifiers.insert(edge.name.clone(), spec);
        }

        let mode = InstallMode {
            workspace: &active.workspace,
            policy: &policy,
            production: false,
            refits_peers: false,
            kept_dev: Vec::new(),
        };
        let installed_lockfile =
            save_manifest_and_lockfile(&self.context, &manifest, &graph, &specifiers, &mode)
                .await?;
        debug::info!("Updated package.json");
        report_changes(&self.context, lockfile.as_ref(), &installed_lockfile);
        report_installed(&self.context, &graph, started);
        Ok(())
    }
}

impl AddPackageActor {
    fn added_package(&self, active: &ActiveWorkspace, literal: &str) -> Result<InstallPackage> {
        let installs_for_development = self.payload.is_dev || self.payload.is_peer;
        let package =
            InstallPackage::from_literal(literal, installs_for_development).without_lock();
        package.validate_name("the command line")?;
        let typed = package.to_string();
        let package = self.relative_to_target(active, package)?;
        refuse_own_folder(active, &package, typed)?;
        let package = in_workspace(active, package)?;
        Ok(if self.payload.is_optional {
            package.optional()
        } else {
            package
        })
    }

    /// The package with a relative location made relative to the target's folder. In a workspace, `-w`
    /// always reads it from the directory craft was started in. Otherwise a path from the target's
    /// folder wins when both exist.
    fn relative_to_target(
        &self,
        active: &ActiveWorkspace,
        package: InstallPackage,
    ) -> Result<InstallPackage> {
        let Some((prefix, path)) = relative_location(&package) else {
            return Ok(package);
        };
        let target = active.target_package()?;
        let target_dir = active.workspace.dir_of(target);
        let in_target = resolve_path(&target_dir, &path);
        let typed = resolve_path(&self.context.invocation_dir, &path);
        let is_sent_to_root = self.payload.workspace_root && active.has_members();
        let is_only_where_typed = !in_target.exists() && typed.exists();
        let means_where_typed = is_sent_to_root || is_only_where_typed;
        let is_already_relative = in_target == typed || !means_where_typed;
        if is_already_relative {
            return Ok(package);
        }

        let relative = fsutil::relative_target(&target_dir.join("package.json"), &typed)
            .to_string_lossy()
            .replace('\\', "/");
        let needs_dot = prefix == WORKSPACE_PREFIX && !relative.starts_with('.');
        let location = match relative.as_str() {
            "" => format!("{prefix}."),
            _ if needs_dot => format!("{prefix}./{relative}"),
            _ => format!("{prefix}{relative}"),
        };
        Ok(match package.version {
            Some(_) => InstallPackage {
                version: Some(location),
                ..package
            },
            None => InstallPackage {
                name: location,
                ..package
            },
        })
    }

    fn spec_to_save(
        &self,
        active: &ActiveWorkspace,
        graph: &ResolutionGraph,
        edge: &Edge,
    ) -> Result<String> {
        match &edge.target {
            EdgeTarget::Package(id) => {
                let artifact = &graph.node(id)?.artifact;
                let spec = saved_spec(edge, artifact, self.payload.is_exact);
                active.registry_spec(&edge.name, spec)
            }
            EdgeTarget::Importer(_) => edge
                .spec
                .clone()
                .with_context(|| format!("{} links to a member without a spec", edge.name)),
        }
    }

    fn section(&self) -> DependencySection {
        if self.payload.is_optional {
            DependencySection::OptionalDependencies
        } else if self.payload.is_dev || self.payload.is_peer {
            DependencySection::DevDependencies
        } else {
            DependencySection::Dependencies
        }
    }
}

/// The prefix and path of a location that depends on the directory it is read from.
fn relative_location(package: &InstallPackage) -> Option<(&'static str, String)> {
    let spec = DependencySpec::parse(&package.name, package.version.as_deref()).ok()?;
    let (prefix, path) = match spec {
        DependencySpec::File { path, .. } => ("file:", path),
        DependencySpec::Link { path, .. } => ("link:", path),
        DependencySpec::Workspace { spec, .. } if spec.starts_with('.') => (WORKSPACE_PREFIX, spec),
        _ => return None,
    };
    let is_in_home = path.starts_with("~/");
    let is_relative = !is_in_home && Path::new(&path).is_relative();
    is_relative.then_some((prefix, path))
}

/// Installing a workspace package's own folder into it would copy or link the package into itself.
fn refuse_own_folder(
    active: &ActiveWorkspace,
    package: &InstallPackage,
    dependency: String,
) -> Result<()> {
    let spec = DependencySpec::parse(&package.name, package.version.as_deref());
    let Ok(DependencySpec::File { path, .. } | DependencySpec::Link { path, .. }) = spec else {
        return Ok(());
    };
    let target_dir = active.workspace.dir_of(active.target_package()?);
    let is_own_folder = is_same_folder(&resolve_path(&target_dir, &path), &target_dir);
    let is_refused = is_own_folder && active.has_members();
    if is_refused {
        return Err(WorkspaceError::SelfDependency { dependency }.into());
    }
    Ok(())
}

fn is_same_folder(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The package as the target package asks for it: a member named without a version is linked. An
/// error when it is the target itself, which only a project of its own may share a name with, or a
/// `workspace:` spec that no member meets.
fn in_workspace(active: &ActiveWorkspace, mut package: InstallPackage) -> Result<InstallPackage> {
    let target = active.target_package()?;
    let spec = DependencySpec::parse(&package.name, package.version.as_deref());
    let is_by_name = matches!(spec, Ok(DependencySpec::Registry { .. }));
    let is_target_itself = is_by_name && target.manifest.name.as_ref() == Some(&package.name);
    if is_target_itself {
        if !active.has_members() {
            return Ok(package);
        }
        return Err(WorkspaceError::SelfDependency {
            dependency: package.to_string(),
        }
        .into());
    }

    let is_member = active.workspace.by_name(&package.name).is_some();
    let is_unversioned_member = is_member && package.version.is_none();
    if is_unversioned_member {
        package.version = Some(MEMBER_SPEC.to_string());
    }
    if let Some(spec) = &package.version {
        active.workspace.local_target(target, &package.name, spec)?;
    }
    Ok(package)
}

/// The project's edge an added package resolved to: matched by name and spec, or for a bare
/// location such as `./libs/x` by the location it is saved under, since its name comes from
/// the package found there.
fn edge_for<'g>(dependencies: &'g [Edge], package: &InstallPackage) -> Option<&'g Edge> {
    let location = package
        .version
        .is_none()
        .then(|| DependencySpec::parse(&package.name, None).ok())
        .flatten()
        .and_then(|spec| spec.location_spec());
    dependencies.iter().find(|edge| match &location {
        Some(location) => edge.spec.as_ref() == Some(location),
        None => edge.name == package.name && edge.spec == package.version,
    })
}

/// The spec written to package.json, as npm saves it: a caret range on the resolved version (or
/// the exact version with `--exact`), kept behind the `npm:` prefix for an alias. Local and URL
/// dependencies keep their location.
fn saved_spec(edge: &Edge, artifact: &ResolvedArtifact, is_exact: bool) -> String {
    let is_registry_package = matches!(artifact.source, ArtifactSource::Registry { .. });
    if !is_registry_package {
        return edge
            .spec
            .clone()
            .unwrap_or_else(|| artifact.version.clone());
    }

    let range = if is_exact {
        artifact.version.clone()
    } else {
        format!("^{}", artifact.version)
    };

    let is_alias = edge.name != artifact.name;
    if is_alias {
        format!("npm:{}@{range}", artifact.name)
    } else {
        range
    }
}

/// Saves into `section` and drops the entry from every other one, so adding with or without
/// `-D` moves an existing dependency rather than listing it twice.
fn save_dependency(
    manifest: &mut ProjectManifest,
    section: DependencySection,
    name: &str,
    spec: &str,
) {
    for other_section in DependencySection::INSTALLED {
        if other_section != section {
            manifest.remove_dependency(other_section, name);
        }
    }
    manifest.set_dependency(section, name, spec);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_add_actor_payload_display() {
        let payload = AddActorPayload {
            packages: vec!["react".to_string(), "lodash".to_string()],
            is_dev: false,
            is_exact: false,
            is_optional: false,
            is_peer: false,
            ignore_scripts: false,
            workspace_root: false,
        };

        assert_eq!(format!("{}", payload), "react lodash");
    }

    #[test]
    fn test_add_actor_creation() {
        let payload = AddActorPayload {
            packages: vec!["test".to_string()],
            is_dev: true,
            is_exact: false,
            is_optional: false,
            is_peer: false,
            ignore_scripts: false,
            workspace_root: false,
        };

        let context = Context::new("/work/app".into(), "/home/me/.craft".into(), false);
        let actor = AddPackageActor::with(context, payload);
        assert_eq!(actor.payload.packages.len(), 1);
        assert!(actor.payload.is_dev);
    }

    #[test]
    fn test_saved_spec_follows_npm_save_rules() {
        let ms = artifact("ms", "2.1.3");
        assert_eq!(saved_spec(&edge("ms", &ms), &ms, false), "^2.1.3");
        assert_eq!(saved_spec(&edge("ms", &ms), &ms, true), "2.1.3");

        let string_width = artifact("string-width", "4.2.3");
        assert_eq!(
            saved_spec(&edge("sw", &string_width), &string_width, false),
            "npm:string-width@^4.2.3"
        );
        assert_eq!(
            saved_spec(&edge("sw", &string_width), &string_width, true),
            "npm:string-width@4.2.3"
        );
    }

    #[test]
    fn test_save_dependency_moves_between_sections() {
        let content =
            "{\n  \"dependencies\": {\n    \"ms\": \"^2.0.0\",\n    \"zod\": \"^3.0.0\"\n  }\n}\n";
        let mut manifest = ProjectManifest::parse("package.json".as_ref(), content).unwrap();

        save_dependency(
            &mut manifest,
            DependencySection::DevDependencies,
            "ms",
            "^2.1.3",
        );

        assert_eq!(
            manifest.render().unwrap(),
            "{\n  \"dependencies\": {\n    \"zod\": \"^3.0.0\"\n  },\n  \"devDependencies\": {\n    \"ms\": \"^2.1.3\"\n  }\n}\n"
        );
    }

    fn artifact(name: &str, version: &str) -> ResolvedArtifact {
        ResolvedArtifact {
            name: name.to_string(),
            version: version.to_string(),
            source: ArtifactSource::Registry {
                tarball_url: String::new(),
            },
            integrity: None,
            platform: Default::default(),
            package: None,
        }
    }

    fn edge(name: &str, artifact: &ResolvedArtifact) -> Edge {
        Edge {
            name: name.to_string(),
            spec: None,
            target: resolver::EdgeTarget::Package(resolver::NodeId::new(
                &artifact.name,
                &artifact.version,
            )),
            kind: resolver::DependencyKind::Production,
        }
    }
}
