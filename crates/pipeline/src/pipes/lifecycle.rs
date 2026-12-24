use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use anyhow::Context as _;
use contract::{Context, Pipeline, Result, ScriptError};
use futures::stream::{self, StreamExt};
use package::{PackageJson, ProjectGraph, ROOT_DIR, Workspace, WorkspacePackage};
use process::{Process, ScriptPackage};
use resolver::{ArtifactSource, DependencyKind, NodeId, ResolutionGraph, ResolvedNode};

use super::bin_modes::OwnFiles;
use super::bins::package_bins;
use super::virtual_store::VirtualStore;

const SCRIPT_CONCURRENCY: usize = 8;

/// A package whose install scripts still have to run, with those scripts in order.
type PendingBuild = (NodeId, ResolvedNode, Vec<(String, String)>);

/// Which dependencies may run install scripts. Nothing runs unless the project trusts the
/// package by name, since install scripts are how compromised packages attack machines.
#[derive(Debug, Clone, Default)]
pub struct ScriptPolicy {
    pub ignore_scripts: bool,
    pub trusted: BTreeSet<String>,
}

impl ScriptPolicy {
    fn allows(&self, name: &str) -> bool {
        !self.ignore_scripts && self.trusted.contains(name)
    }

    /// Recorded with the installed state, so changing the policy re-runs the install.
    pub fn describe(&self) -> String {
        if self.ignore_scripts {
            return "scripts: ignored".to_string();
        }
        let trusted: Vec<&str> = self.trusted.iter().map(String::as_str).collect();
        format!("scripts: trusted {}", trusted.join(","))
    }
}

#[derive(Debug, Default)]
pub struct LifecycleReport {
    /// Packages with install scripts the policy did not allow, by instance id.
    pub skipped: Vec<String>,
}

/// Runs dependencies' `preinstall` / `install` / `postinstall` scripts once per virtual store
/// entry, dependencies before their dependents.
pub struct LifecyclePipe {
    context: Context,
    graph: ResolutionGraph,
    policy: ScriptPolicy,
    store: VirtualStore,
}

impl LifecyclePipe {
    pub fn new(context: &Context, graph: ResolutionGraph, policy: ScriptPolicy) -> Self {
        Self {
            store: VirtualStore::new(&context.root_node_modules()),
            context: context.clone(),
            graph,
            policy,
        }
    }

    /// Packages that still have install scripts to run here: installed on this platform, not a
    /// `link:` target, and not built before.
    fn pending(&self) -> Vec<PendingBuild> {
        self.graph
            .nodes
            .iter()
            .filter(|(_, node)| node.artifact.platform.supports(&self.context.platform))
            .filter(|(_, node)| !matches!(node.artifact.source, ArtifactSource::Link { .. }))
            .filter(|(id, node)| !self.store.built_marker(id, &node.artifact).exists())
            .filter_map(|(id, node)| {
                let package_dir = self.store.package_dir(id, &node.artifact);
                let manifest = installed_manifest(&package_dir)?;
                let scripts: Vec<(String, String)> = manifest
                    .install_scripts(&package_dir)
                    .into_iter()
                    .map(|(event, script)| (event.to_string(), script))
                    .collect();
                (!scripts.is_empty()).then(|| (id.clone(), node.clone(), scripts))
            })
            .collect()
    }

    /// Builds one package: re-imports it by copy first, so its scripts can't write through
    /// hardlinks into the shared store, then runs each script and marks the entry built.
    async fn build(
        &self,
        node_id: &NodeId,
        node: &ResolvedNode,
        scripts: &[(String, String)],
    ) -> Result<()> {
        let package_dir = self.store.package_dir(node_id, &node.artifact);
        let is_from_store = !matches!(node.artifact.source, ArtifactSource::Directory { .. });
        if is_from_store {
            fsutil::replace_with_copy(&node.artifact.package_dir(&self.context), &package_dir, &[])
                .await
                .with_context(|| format!("failed to prepare {node_id} for its install scripts"))?;
        }

        let manifest_path = package_dir.join("package.json");
        let package = ScriptPackage {
            name: Some(&node.artifact.name),
            version: Some(&node.artifact.version),
            manifest_path: &manifest_path,
        };
        run_captured(
            &self.context,
            node_id.as_str(),
            &package_dir,
            &package,
            scripts,
        )
        .await?;

        fsutil::write_if_changed(&self.store.built_marker(node_id, &node.artifact), b"").await?;
        self.context
            .reporter
            .line(format!("Ran install scripts of {node_id}"));
        Ok(())
    }

    /// A package only optional dependencies lead to may fail its scripts without failing the
    /// install; its entry is removed either way, so the next install retries the build.
    async fn handle_failure(
        &self,
        node_id: &NodeId,
        node: &ResolvedNode,
        error: anyhow::Error,
        required: &HashSet<NodeId>,
    ) -> Result<()> {
        fsutil::remove_entry(&self.store.entry_dir(node_id, &node.artifact)).await?;
        if required.contains(node_id) {
            return Err(error);
        }
        self.context
            .reporter
            .warn(format!("skipping optional {node_id}: {error:#}"));
        Ok(())
    }
}

impl Pipeline<LifecycleReport> for LifecyclePipe {
    async fn run(&self) -> Result<LifecycleReport> {
        let mut report = LifecycleReport::default();
        if self.policy.ignore_scripts {
            return Ok(report);
        }

        let (allowed, skipped): (Vec<_>, Vec<_>) = self
            .pending()
            .into_iter()
            .partition(|(_, node, _)| self.policy.allows(&node.artifact.name));
        report.skipped = skipped.iter().map(|(id, ..)| id.to_string()).collect();
        if allowed.is_empty() {
            return Ok(report);
        }

        self.context.reporter.status("Running install scripts");
        let required = required_nodes(&self.graph);
        let depths = dependency_depths(&self.graph);
        let mut waves: BTreeMap<usize, Vec<_>> = BTreeMap::new();
        for build in allowed {
            let depth = depths.get(&build.0).copied().unwrap_or_default();
            waves.entry(depth).or_default().push(build);
        }

        for wave in waves.into_values() {
            let required = &required;
            let results: Vec<Result<()>> = stream::iter(wave)
                .map(|(id, node, scripts)| async move {
                    match self.build(&id, &node, &scripts).await {
                        Ok(()) => Ok(()),
                        Err(error) => self.handle_failure(&id, &node, error, required).await,
                    }
                })
                .buffer_unordered(SCRIPT_CONCURRENCY)
                .collect()
                .await;
            results.into_iter().collect::<Result<()>>()?;
        }
        Ok(report)
    }
}

/// The package.json shipped inside the installed package: registry metadata may leave
/// `scripts` out, the package itself never does.
fn installed_manifest(package_dir: &Path) -> Option<PackageJson> {
    let content = std::fs::read_to_string(package_dir.join("package.json")).ok()?;
    serde_json::from_str(&content).ok()
}

/// Nodes reachable from the importers without passing through an optional dependency below them.
fn required_nodes(graph: &ResolutionGraph) -> HashSet<NodeId> {
    let mut required = HashSet::new();
    let mut pending: Vec<&NodeId> = graph
        .importers
        .values()
        .flat_map(|importer| &importer.dependencies)
        .filter_map(|edge| edge.target.package())
        .collect();
    while let Some(id) = pending.pop() {
        if !required.insert(id.clone()) {
            continue;
        }
        let Some(node) = graph.nodes.get(id) else {
            continue;
        };
        pending.extend(
            node.dependencies
                .iter()
                .filter(|edge| edge.kind != DependencyKind::Optional)
                .filter_map(|edge| edge.target.package()),
        );
    }
    required
}

/// How far each node is from the leaves of the graph, so builds can run deepest-dependency
/// first. Cycles are cut where they close.
fn dependency_depths(graph: &ResolutionGraph) -> HashMap<NodeId, usize> {
    let mut depths = HashMap::new();
    for id in graph.nodes.keys() {
        depth_of(graph, id, &mut depths, &mut HashSet::new());
    }
    depths
}

fn depth_of<'g>(
    graph: &'g ResolutionGraph,
    id: &'g NodeId,
    depths: &mut HashMap<NodeId, usize>,
    visiting: &mut HashSet<&'g NodeId>,
) -> usize {
    if let Some(depth) = depths.get(id) {
        return *depth;
    }
    if !visiting.insert(id) {
        return 0;
    }
    let depth = graph.nodes.get(id).map_or(0, |node| {
        node.dependencies
            .iter()
            .filter_map(|edge| edge.target.package())
            .map(|target| depth_of(graph, target, depths, visiting) + 1)
            .max()
            .unwrap_or(0)
    });
    visiting.remove(id);
    depths.insert(id.clone(), depth);
    depth
}

/// Runs `scripts` one after the other in `dir`, showing their output only when one fails or craft
/// is debugging. `label` names the package in the error.
async fn run_captured(
    context: &Context,
    label: &str,
    dir: &Path,
    package: &ScriptPackage<'_>,
    scripts: &[(String, String)],
) -> Result<()> {
    for (event, script) in scripts {
        debug::info!("Running {event} of {label}: {script}");
        let (code, output) = Process::shell(script)
            .lifecycle(event, script)
            .script_env(dir, &context.invocation_dir, package)?
            .run_captured()
            .await?;
        if context.debug {
            eprint!("{output}");
        }
        if code != 0 {
            return Err(ScriptError::InstallFailed {
                package: label.to_string(),
                event: event.clone(),
                code,
                output,
            }
            .into());
        }
    }
    Ok(())
}

/// Runs the install lifecycle of every workspace package but the root, dependencies before their
/// dependents. When one fails, the others of its level still finish. The root's scripts run last
/// whatever depends on it, so a cycle through it doesn't put its members on one level.
pub async fn run_member_scripts(context: &Context, workspace: &Workspace) -> Result<()> {
    let has_scripts = workspace
        .members()
        .any(|member| !project_scripts(&member.manifest).is_empty());
    if !has_scripts {
        return Ok(());
    }

    context
        .reporter
        .status("Running scripts of workspace packages");
    let graph = ProjectGraph::new(workspace);
    for level in graph.without(ROOT_DIR).levels() {
        let level: Vec<&WorkspacePackage> = workspace
            .members()
            .filter(|member| level.contains(&member.dir))
            .collect();
        let runs: Vec<_> = level
            .iter()
            .map(|member| async move {
                let result = run_scripts_of(context, workspace, member).await;
                (member.dir.as_str(), result)
            })
            .collect();
        let results: BTreeMap<&str, Result<()>> = stream::iter(runs)
            .buffer_unordered(SCRIPT_CONCURRENCY)
            .collect()
            .await;
        results.into_values().collect::<Result<()>>()?;

        let mut dependents = BTreeSet::new();
        for member in level {
            let dependents_of_member = graph.dependents(&member.dir);
            if dependents_of_member.is_empty() {
                continue;
            }
            make_bins_executable(context, workspace, member).await;
            dependents.extend(dependents_of_member);
        }
        for dir in dependents {
            let bin_dir = workspace.root.join(dir).join("node_modules/.bin");
            fsutil::refresh_bins(&bin_dir).await?;
        }
    }
    Ok(())
}

async fn run_scripts_of(
    context: &Context,
    workspace: &Workspace,
    member: &WorkspacePackage,
) -> Result<()> {
    let dir = workspace.dir_of(member);
    let manifest_path = dir.join("package.json");
    let package = ScriptPackage {
        name: member.manifest.name.as_deref(),
        version: member.manifest.version.as_deref(),
        manifest_path: &manifest_path,
    };
    let scripts = project_scripts(&member.manifest);
    run_captured(context, &member.dir, &dir, &package, &scripts).await
}

/// Linking made the bins that existed executable; a script may have built the others since.
async fn make_bins_executable(context: &Context, workspace: &Workspace, member: &WorkspacePackage) {
    let dir = workspace.dir_of(member);
    let name = member.display_name();
    let bins = package_bins(name, &member.manifest, &dir);
    if bins.is_empty() {
        return;
    }
    let own_files = OwnFiles::of_member(context, &dir).await;
    for (bin_name, bin) in bins {
        own_files
            .make_executable(context, name, &bin_name, &dir.join(bin))
            .await;
    }
}

/// The scripts installing runs for a package of the user's own, in order.
fn project_scripts(manifest: &PackageJson) -> Vec<(String, String)> {
    ["preinstall", "install", "postinstall", "prepare"]
        .into_iter()
        .filter_map(|event| {
            let script = manifest.scripts.as_ref()?.get(event)?;
            Some((event.to_string(), script.clone()))
        })
        .collect()
}

/// Runs the install lifecycle (`preinstall`, `install`, `postinstall`, `prepare`) of the project,
/// or of a workspace's root, with its output shown, as npm does after installing dependencies.
pub async fn run_project_scripts(context: &Context, manifest: &PackageJson) -> Result<()> {
    let manifest_path = context.root.join("package.json");
    let package = ScriptPackage {
        name: manifest.name.as_deref(),
        version: manifest.version.as_deref(),
        manifest_path: &manifest_path,
    };

    for (event, script) in project_scripts(manifest) {
        let code = Process::shell(&script)
            .lifecycle(&event, &script)
            .script_env(&context.root, &context.invocation_dir, &package)?
            .run()
            .await?;
        if code != 0 {
            return Err(ScriptError::Failed { name: event, code }.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lockfile::ROOT_IMPORTER;
    use resolver::{Edge, EdgeTarget, GraphImporter, ResolvedArtifact};

    fn node(dependencies: &[(&str, DependencyKind)]) -> ResolvedNode {
        ResolvedNode {
            artifact: ResolvedArtifact {
                name: "pkg".to_string(),
                version: "1.0.0".to_string(),
                source: ArtifactSource::Registry {
                    tarball_url: String::new(),
                },
                integrity: None,
                platform: Default::default(),
                package: None,
            },
            dependencies: dependencies
                .iter()
                .map(|(target, kind)| Edge {
                    name: target.to_string(),
                    spec: None,
                    target: EdgeTarget::Package(NodeId::new(target, "1.0.0")),
                    kind: *kind,
                })
                .collect(),
            peers: Vec::new(),
        }
    }

    fn graph() -> ResolutionGraph {
        let id = |name: &str| NodeId::new(name, "1.0.0");
        let importer = GraphImporter {
            dir: "/work/app".into(),
            manifest: serde_json::from_str("{}").unwrap(),
            dependencies: vec![Edge {
                name: "app".to_string(),
                spec: None,
                target: EdgeTarget::Package(id("app")),
                kind: DependencyKind::Production,
            }],
        };
        ResolutionGraph {
            importers: BTreeMap::from([(ROOT_IMPORTER.to_string(), importer)]),
            nodes: BTreeMap::from([
                (
                    id("app"),
                    node(&[
                        ("native", DependencyKind::Production),
                        ("fsevents", DependencyKind::Optional),
                    ]),
                ),
                (
                    id("native"),
                    node(&[("bindings", DependencyKind::Production)]),
                ),
                (
                    id("bindings"),
                    node(&[("native", DependencyKind::Production)]),
                ),
                (id("fsevents"), node(&[])),
            ]),
        }
    }

    #[test]
    fn test_required_nodes_exclude_optional_only_packages() {
        let required = required_nodes(&graph());
        assert!(required.contains(&NodeId::new("native", "1.0.0")));
        assert!(!required.contains(&NodeId::new("fsevents", "1.0.0")));
    }

    #[test]
    fn test_dependencies_build_before_dependents_even_in_cycles() {
        let depths = dependency_depths(&graph());
        let depth = |name: &str| depths[&NodeId::new(name, "1.0.0")];
        assert!(depth("app") > depth("native"));
        assert!(depth("app") > depth("fsevents"));
        assert_eq!(depth("fsevents"), 0);
    }

    #[test]
    fn test_links_between_importers_are_not_nodes() {
        let mut graph = graph();
        let link = || Edge {
            name: "ui".to_string(),
            spec: None,
            target: EdgeTarget::Importer("packages/ui".to_string()),
            kind: DependencyKind::Peer,
        };
        let expected_depths = dependency_depths(&graph);
        let expected_required = required_nodes(&graph);
        for importer in graph.importers.values_mut() {
            importer.dependencies.push(link());
        }
        for node in graph.nodes.values_mut() {
            node.dependencies.push(link());
        }

        assert_eq!(dependency_depths(&graph), expected_depths);
        assert_eq!(required_nodes(&graph), expected_required);
    }

    #[test]
    fn test_policy_requires_trust_and_describes_itself() {
        let policy = ScriptPolicy {
            ignore_scripts: false,
            trusted: BTreeSet::from(["bcrypt".to_string(), "esbuild".to_string()]),
        };
        assert!(policy.allows("bcrypt"));
        assert!(!policy.allows("evil"));
        assert_eq!(policy.describe(), "scripts: trusted bcrypt,esbuild");

        let ignored = ScriptPolicy {
            ignore_scripts: true,
            ..policy
        };
        assert!(!ignored.allows("bcrypt"));
        assert_eq!(ignored.describe(), "scripts: ignored");
    }
}
