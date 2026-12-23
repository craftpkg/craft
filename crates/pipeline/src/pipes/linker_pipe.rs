use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use contract::{Context, Pipeline, PlatformError, Result};
use futures::stream::{self, StreamExt};
use node_semver::Version;
use resolver::{ArtifactSource, DependencyKind, Edge, NodeId, ResolutionGraph, ResolvedNode};

use super::bins::package_bins;
use super::prune::prune_to_graph;
use super::virtual_store::{VirtualStore, entry_name};

const LINK_CONCURRENCY: usize = 16;
const COPY_EXCLUDED: [&str; 2] = ["node_modules", ".git"];

/// Lays the graph out under the project's `node_modules`: every package in the virtual store
/// (`.craft/<entry>/node_modules/<name>`) with its dependencies linked beside it, every package
/// name hoisted once into `.craft/node_modules`, and the project's own dependencies linked at
/// the top. Whatever the graph no longer contains is pruned. Nothing outside the project is
/// written.
pub struct LinkerPipe {
    context: Context,
    graph: ResolutionGraph,
    store: VirtualStore,
}

impl LinkerPipe {
    pub fn new(context: &Context, graph: ResolutionGraph) -> Self {
        Self {
            store: VirtualStore::new(&context.project_node_modules()),
            context: context.clone(),
            graph,
        }
    }

    /// Imports a package into its virtual store entry: store entries once (they never change),
    /// `file:` directories afresh from their source every install, `link:` targets not at all.
    async fn import_package(&self, node_id: &NodeId, node: &ResolvedNode) -> Result<()> {
        if !self.supports(node) {
            return Ok(());
        }
        let dest = self.store.package_dir(node_id, &node.artifact);
        let imported = match &node.artifact.source {
            ArtifactSource::Link { .. } => return Ok(()),
            ArtifactSource::Directory { path } => {
                fsutil::replace_with_copy(path, &dest, &COPY_EXCLUDED).await
            }
            _ => fsutil::import_dir(&node.artifact.package_dir(&self.context), &dest, true).await,
        };
        imported.with_context(|| format!("failed to import {node_id} into node_modules"))
    }

    /// Links a package's dependencies beside it in its virtual store entry.
    async fn link_dependencies(&self, node_id: &NodeId, node: &ResolvedNode) -> Result<()> {
        let is_link = matches!(node.artifact.source, ArtifactSource::Link { .. });
        if is_link || node.dependencies.is_empty() {
            return Ok(());
        }

        let modules_dir = self.store.modules_dir(node_id, &node.artifact);
        for edge in &node.dependencies {
            let is_self_reference = edge.name == node.artifact.name;
            if is_self_reference {
                continue;
            }
            if !self.is_installable(edge, &node_id.to_string())? {
                continue;
            }
            self.link_edge(edge, &modules_dir).await?;
        }
        Ok(())
    }

    /// Links the bins of a package's dependencies beside it. Linking a bin makes its file
    /// executable, so the dependencies must be imported first.
    async fn link_dependency_bins(&self, node_id: &NodeId, node: &ResolvedNode) -> Result<()> {
        let is_link = matches!(node.artifact.source, ArtifactSource::Link { .. });
        if is_link || node.dependencies.is_empty() {
            return Ok(());
        }
        let modules_dir = self.store.modules_dir(node_id, &node.artifact);
        self.link_bins(&node.dependencies, &modules_dir).await
    }

    /// Links `<modules_dir>/<edge.name>` to the package the edge resolved to.
    async fn link_edge(&self, edge: &Edge, modules_dir: &Path) -> Result<()> {
        let package_dir = self.target_dir(edge)?;
        self.link_dir(&package_dir, &modules_dir.join(&edge.name))
            .await
    }

    /// Hoists one package per name into `.craft/node_modules`: the project's own dependency
    /// when it has one, otherwise the highest version in the graph.
    async fn hoist(&self) -> Result<()> {
        let mut hoisted: BTreeMap<&str, &Edge> = BTreeMap::new();
        for root in &self.graph.roots {
            hoisted.entry(&root.name).or_insert(root);
        }
        let root_names: Vec<&str> = hoisted.keys().copied().collect();

        for node in self.graph.nodes.values() {
            for edge in &node.dependencies {
                let is_root_name = root_names.contains(&edge.name.as_str());
                if is_root_name {
                    continue;
                }
                let is_newer = match hoisted.get(edge.name.as_str()) {
                    Some(current) => self.version_of(edge) > self.version_of(current),
                    None => true,
                };
                if is_newer {
                    hoisted.insert(&edge.name, edge);
                }
            }
        }

        let hoist_dir = &self.store.hoist_dir();
        let installed = hoisted.into_iter().filter(|(_, edge)| {
            self.graph
                .target(edge)
                .is_ok_and(|node| self.supports(node))
        });
        let links: Vec<_> = installed
            .map(|(name, edge)| async move {
                let package_dir = self.target_dir(edge)?;
                self.link_dir(&package_dir, &hoist_dir.join(name)).await
            })
            .collect();
        run_all(links).await
    }

    /// Links the bins of `edges` into `node_modules/.bin`, one package at a time in name order,
    /// so when two packages declare the same bin the first keeps it on every install.
    async fn link_bins(&self, edges: &[Edge], node_modules: &Path) -> Result<()> {
        let mut edges: Vec<&Edge> = edges.iter().collect();
        edges.sort_by(|a, b| a.name.cmp(&b.name));
        let bin_dir = node_modules.join(".bin");
        let mut owners: HashMap<String, &str> = HashMap::new();

        for edge in edges {
            let target = self.graph.target(edge)?;
            if !self.supports(target) {
                continue;
            }
            let artifact = &target.artifact;
            let Some(manifest) = &artifact.package else {
                continue;
            };
            let package_dir = node_modules.join(&edge.name);

            for (bin_name, bin_path) in package_bins(&artifact.name, manifest, &package_dir) {
                if let Some(owner) = owners.get(&bin_name) {
                    self.context.reporter.warn(format!(
                        "bin {bin_name} of {} conflicts with {owner}; keeping {owner}'s",
                        edge.name
                    ));
                    continue;
                }

                let source = package_dir.join(&bin_path);
                fsutil::link_bin(&source, &bin_dir.join(&bin_name)).await?;
                debug::info!("Linked bin {} -> {:?}", bin_name, source);
                owners.insert(bin_name, &edge.name);
            }
        }
        Ok(())
    }

    fn supports(&self, node: &ResolvedNode) -> bool {
        node.artifact.platform.supports(&self.context.platform)
    }

    /// Whether `edge`'s package is installed here: packages for other platforms are skipped,
    /// which is only allowed for optional dependencies.
    fn is_installable(&self, edge: &Edge, dependent: &str) -> Result<bool> {
        let target = self.graph.target(edge)?;
        if self.supports(target) {
            return Ok(true);
        }
        if edge.kind == DependencyKind::Optional {
            return Ok(false);
        }
        Err(PlatformError::Unsupported {
            package: edge.target.to_string(),
            platform: self.context.platform.to_string(),
            dependent: dependent.to_string(),
        }
        .into())
    }

    fn target_dir(&self, edge: &Edge) -> Result<PathBuf> {
        let target = self.graph.target(edge)?;
        Ok(self.store.package_dir(&edge.target, &target.artifact))
    }

    fn version_of(&self, edge: &Edge) -> Option<Version> {
        let artifact = &self.graph.nodes.get(&edge.target)?.artifact;
        Version::parse(&artifact.version).ok()
    }

    /// Links within the project are relative, so the project can be moved; links to `link:`
    /// targets elsewhere stay absolute.
    async fn link_dir(&self, target: &Path, link: &Path) -> Result<()> {
        let is_inside_node_modules = target.starts_with(self.context.project_node_modules());
        let link_target = if is_inside_node_modules {
            fsutil::relative_target(link, target)
        } else {
            target.to_path_buf()
        };
        fsutil::force_symlink_dir(&link_target, link).await?;
        debug::info!("Linked {:?} -> {:?}", link, link_target);
        Ok(())
    }
}

impl Pipeline<()> for LinkerPipe {
    async fn run(&self) -> Result<()> {
        let node_modules = &self.context.project_node_modules();
        let is_fresh = !node_modules.exists();
        fsutil::ensure_dir(node_modules).await?;
        self.context
            .reporter
            .status(format!("Linking {} packages", self.graph.nodes.len()));
        let nodes = &self.graph.nodes;
        let mut roots = Vec::new();
        for root in &self.graph.roots {
            if self.is_installable(root, "the project")? {
                roots.push(root);
            }
        }

        let imports: Vec<_> = nodes
            .iter()
            .map(|(id, node)| self.import_package(id, node))
            .collect();
        let dependency_links: Vec<_> = nodes
            .iter()
            .map(|(id, node)| self.link_dependencies(id, node))
            .collect();
        let root_links: Vec<_> = roots
            .iter()
            .map(|root| self.link_edge(root, node_modules))
            .collect();
        let links = async {
            run_all(dependency_links).await?;
            self.hoist().await?;
            run_all(root_links).await
        };
        // Imports are cloned one at a time by the filesystem, so links are made meanwhile.
        futures::try_join!(run_all(imports), links)?;
        let bins: Vec<_> = nodes
            .iter()
            .map(|(id, node)| self.link_dependency_bins(id, node))
            .collect();
        run_all(bins).await?;
        self.link_bins(&self.graph.roots, node_modules).await?;

        if is_fresh {
            return Ok(());
        }
        let root_names: HashSet<String> = self
            .graph
            .roots
            .iter()
            .map(|root| root.name.clone())
            .collect();
        let entries: HashSet<String> = nodes
            .iter()
            .map(|(id, node)| entry_name(id, &node.artifact))
            .collect();
        prune_to_graph(node_modules, &root_names, &entries)
            .await
            .context("failed to prune node_modules")
    }
}

async fn run_all(tasks: Vec<impl Future<Output = Result<()>>>) -> Result<()> {
    let results: Vec<Result<()>> = stream::iter(tasks)
        .buffer_unordered(LINK_CONCURRENCY)
        .collect()
        .await;
    results.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use resolver::{DependencyKind, ResolvedArtifact};
    use std::fs::File;
    use std::io::Write;
    use tempfile::tempdir;
    use tokio::fs;

    #[tokio::test]
    async fn test_link_binaries() -> Result<()> {
        let temp_home = tempdir()?;
        let temp_cwd = tempdir()?;
        let context = Context::new(
            temp_cwd.path().to_path_buf(),
            temp_home.path().to_path_buf(),
            false,
        );

        let pkg_name = "test-pkg";
        let pkg_version = "1.0.0";

        let pkg_json = package::PackageJson {
            name: Some(pkg_name.to_string()),
            version: Some(pkg_version.to_string()),
            scripts: None,
            dependencies: None,
            dev_dependencies: None,
            dist: None,
            bin: Some(package::PackageBin::String("cli.js".to_string())),
            other: HashMap::new(),
        };

        let artifact = ResolvedArtifact {
            name: pkg_name.to_string(),
            version: pkg_version.to_string(),
            source: resolver::ArtifactSource::Registry {
                tarball_url: "http://example.com".to_string(),
            },
            integrity: None,
            platform: Default::default(),
            package: Some(pkg_json),
        };

        let pkg_dir = artifact.package_dir(&context);
        fs::create_dir_all(&pkg_dir).await?;
        {
            let mut file = File::create(pkg_dir.join("cli.js"))?;
            writeln!(file, "#!/usr/bin/env node")?;
            writeln!(file, "console.log('hello');")?;
        }

        let node_id = NodeId::new(pkg_name, pkg_version);
        let graph = ResolutionGraph {
            roots: vec![Edge {
                name: pkg_name.to_string(),
                spec: Some(pkg_version.to_string()),
                target: node_id.clone(),
                kind: DependencyKind::Production,
            }],
            nodes: [(
                node_id,
                ResolvedNode {
                    artifact,
                    dependencies: vec![],
                    peers: vec![],
                },
            )]
            .into(),
        };
        let pipe = LinkerPipe::new(&context, graph);
        pipe.run().await?;

        // Verify
        let bin_link = temp_cwd
            .path()
            .join("node_modules")
            .join(".bin")
            .join(pkg_name);
        assert_eq!(
            fsutil::bin_target(&bin_link).await,
            Some(temp_cwd.path().join("node_modules/test-pkg/cli.js"))
        );
        #[cfg(unix)]
        assert_eq!(
            tokio::fs::read_link(&bin_link).await?,
            PathBuf::from("../test-pkg/cli.js")
        );

        Ok(())
    }
}
