use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use contract::{Context, Pipeline, PlatformError, Result};
use futures::stream::{self, StreamExt};
use lockfile::ROOT_IMPORTER;
use node_semver::Version;
use resolver::{
    ArtifactSource, DependencyKind, Edge, EdgeTarget, NodeId, ResolutionGraph, ResolvedNode,
};

use super::bins::package_bins;
use super::prune::{KeptLinks, prune_to_graph};
use super::virtual_store::{VirtualStore, entry_name};

const LINK_CONCURRENCY: usize = 16;
const COPY_EXCLUDED: [&str; 2] = ["node_modules", ".git"];

/// Lays the graph out: every package in the virtual store of the root's `node_modules`
/// (`.craft/<entry>/node_modules/<name>`) with its dependencies linked beside it, every package
/// name hoisted once into `.craft/node_modules`, and each importer's own dependencies linked at
/// the top of its `node_modules`. Whatever the graph no longer contains is pruned. Nothing
/// outside the project or workspace is written.
pub struct LinkerPipe {
    context: Context,
    graph: ResolutionGraph,
    store: VirtualStore,
}

impl LinkerPipe {
    pub fn new(context: &Context, graph: ResolutionGraph) -> Self {
        Self {
            store: VirtualStore::new(&context.root_node_modules()),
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

    /// Links `<modules_dir>/<edge.name>` to what the edge resolved to.
    async fn link_edge(&self, edge: &Edge, modules_dir: &Path) -> Result<()> {
        let package_dir = self.target_dir(&edge.target)?;
        self.link_dir(&package_dir, &modules_dir.join(&edge.name))
            .await
    }

    /// Hoists one package per name into `.craft/node_modules`: the root's own dependency when it
    /// has one, otherwise the highest version in the graph.
    async fn hoist(&self) -> Result<()> {
        let mut hoisted: BTreeMap<&str, &NodeId> = BTreeMap::new();
        let root_dependencies = self
            .graph
            .importers
            .get(ROOT_IMPORTER)
            .into_iter()
            .flat_map(|root| &root.dependencies);
        for edge in root_dependencies {
            if let Some(id) = edge.target.package() {
                hoisted.entry(&edge.name).or_insert(id);
            }
        }
        let root_names: Vec<&str> = hoisted.keys().copied().collect();

        for node in self.graph.nodes.values() {
            for edge in &node.dependencies {
                let Some(id) = edge.target.package() else {
                    continue;
                };
                let is_root_name = root_names.contains(&edge.name.as_str());
                if is_root_name {
                    continue;
                }
                let is_newer = match hoisted.get(edge.name.as_str()) {
                    Some(current) => self.version_of(id) > self.version_of(current),
                    None => true,
                };
                if is_newer {
                    hoisted.insert(&edge.name, id);
                }
            }
        }

        let hoist_dir = &self.store.hoist_dir();
        let installed = hoisted
            .into_iter()
            .filter(|(_, id)| self.graph.node(id).is_ok_and(|node| self.supports(node)));
        let links: Vec<_> = installed
            .map(|(name, id)| async move {
                let package_dir = self.package_dir(id)?;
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
            let Some(id) = edge.target.package() else {
                continue;
            };
            let target = self.graph.node(id)?;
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
        let Some(id) = edge.target.package() else {
            return Ok(true);
        };
        if self.supports(self.graph.node(id)?) {
            return Ok(true);
        }
        if edge.kind == DependencyKind::Optional {
            return Ok(false);
        }
        Err(PlatformError::Unsupported {
            package: id.to_string(),
            platform: self.context.platform.to_string(),
            dependent: dependent.to_string(),
        }
        .into())
    }

    fn target_dir(&self, target: &EdgeTarget) -> Result<PathBuf> {
        match target {
            EdgeTarget::Package(id) => self.package_dir(id),
            EdgeTarget::Importer(id) => {
                let importer = self.graph.importers.get(id).with_context(|| {
                    format!("workspace package {id} is missing from the resolution graph")
                })?;
                Ok(importer.dir.clone())
            }
        }
    }

    fn package_dir(&self, id: &NodeId) -> Result<PathBuf> {
        let node = self.graph.node(id)?;
        Ok(self.store.package_dir(id, &node.artifact))
    }

    fn version_of(&self, id: &NodeId) -> Option<Version> {
        let artifact = &self.graph.nodes.get(id)?.artifact;
        Version::parse(&artifact.version).ok()
    }

    /// Links into the root's `node_modules` are relative, so the project can be moved; links to
    /// `link:` targets elsewhere stay absolute.
    async fn link_dir(&self, target: &Path, link: &Path) -> Result<()> {
        let is_inside_node_modules = target.starts_with(self.context.root_node_modules());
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
        let root_node_modules = &self.context.root_node_modules();
        let is_store_fresh = !root_node_modules.exists();
        let mut previously_linked = Vec::new();
        for importer in self.graph.importers.values() {
            let node_modules = importer.dir.join("node_modules");
            if node_modules.exists() {
                let names = importer.dependencies.iter().map(|edge| edge.name.clone());
                previously_linked.push(KeptLinks {
                    names: names.collect(),
                    node_modules: node_modules.clone(),
                });
            }
            fsutil::ensure_dir(&node_modules).await?;
        }
        self.context
            .reporter
            .status(format!("Linking {} packages", self.graph.nodes.len()));
        let nodes = &self.graph.nodes;
        let mut direct_dependencies = Vec::new();
        for importer in self.graph.importers.values() {
            for edge in &importer.dependencies {
                if self.is_installable(edge, "the project")? {
                    direct_dependencies.push((edge, importer.dir.join("node_modules")));
                }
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
        let direct_links: Vec<_> = direct_dependencies
            .iter()
            .map(|(edge, node_modules)| self.link_edge(edge, node_modules))
            .collect();
        let links = async {
            run_all(dependency_links).await?;
            self.hoist().await?;
            run_all(direct_links).await
        };
        // Imports are cloned one at a time by the filesystem, so links are made meanwhile.
        futures::try_join!(run_all(imports), links)?;
        let bins: Vec<_> = nodes
            .iter()
            .map(|(id, node)| self.link_dependency_bins(id, node))
            .collect();
        run_all(bins).await?;
        for importer in self.graph.importers.values() {
            self.link_bins(&importer.dependencies, &importer.dir.join("node_modules"))
                .await?;
        }

        let has_nothing_to_prune = is_store_fresh && previously_linked.is_empty();
        if has_nothing_to_prune {
            return Ok(());
        }
        let entries: HashSet<String> = nodes
            .iter()
            .map(|(id, node)| entry_name(id, &node.artifact))
            .collect();
        prune_to_graph(root_node_modules, &previously_linked, &entries)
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
    use resolver::{DependencyKind, GraphImporter, ResolvedArtifact};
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
        let importer = GraphImporter {
            dir: temp_cwd.path().to_path_buf(),
            manifest: serde_json::from_str("{}")?,
            dependencies: vec![Edge {
                name: pkg_name.to_string(),
                spec: Some(pkg_version.to_string()),
                target: EdgeTarget::Package(node_id.clone()),
                kind: DependencyKind::Production,
            }],
        };
        let graph = ResolutionGraph {
            importers: [(ROOT_IMPORTER.to_string(), importer)].into(),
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

    #[tokio::test]
    async fn test_links_and_prunes_every_importer() -> Result<()> {
        let home = tempdir()?;
        let repo = tempdir()?;
        let context = Context::new(repo.path().into(), home.path().into(), false);
        let importer = |dir: &str, dependencies: Vec<Edge>| GraphImporter {
            dir: repo.path().join(dir),
            manifest: serde_json::from_str("{}").unwrap(),
            dependencies,
        };
        let edge = |name: &str, target: EdgeTarget| Edge {
            name: name.to_string(),
            spec: None,
            target,
            kind: DependencyKind::Production,
        };
        let artifact = ResolvedArtifact {
            name: "ms".to_string(),
            version: "2.1.3".to_string(),
            source: ArtifactSource::Registry {
                tarball_url: String::new(),
            },
            integrity: None,
            platform: Default::default(),
            package: None,
        };
        let package_dir = artifact.package_dir(&context);
        fs::create_dir_all(&package_dir).await?;
        fs::write(package_dir.join("package.json"), "{}").await?;
        fs::create_dir_all(repo.path().join("packages/ui")).await?;

        let ms = NodeId::new("ms", "2.1.3");
        let web = vec![
            edge("ms", EdgeTarget::Package(ms.clone())),
            edge("ui", EdgeTarget::Importer("packages/ui".to_string())),
        ];
        let peer = Edge {
            kind: DependencyKind::Peer,
            ..edge("ui", EdgeTarget::Importer("packages/ui".to_string()))
        };
        let mut graph = ResolutionGraph {
            importers: BTreeMap::from([
                ("apps/web".to_string(), importer("apps/web", web)),
                ("packages/ui".to_string(), importer("packages/ui", vec![])),
            ]),
            nodes: BTreeMap::from([(
                ms,
                ResolvedNode {
                    artifact,
                    dependencies: vec![peer],
                    peers: vec![],
                },
            )]),
        };
        LinkerPipe::new(&context, graph.clone()).run().await?;

        let web_modules = repo.path().join("apps/web/node_modules");
        assert!(web_modules.join("ms/package.json").exists());
        assert_eq!(
            web_modules.join("ui").canonicalize()?,
            repo.path().join("packages/ui").canonicalize()?
        );
        let store = repo.path().join("node_modules/.craft");
        assert_eq!(
            store.join("ms@2.1.3/node_modules/ui").canonicalize()?,
            repo.path().join("packages/ui").canonicalize()?
        );
        assert!(!web_modules.join(".craft").exists());

        graph
            .importers
            .insert("apps/web".to_string(), importer("apps/web", vec![]));
        graph.nodes.clear();
        LinkerPipe::new(&context, graph).run().await?;

        assert!(!web_modules.join("ms").is_symlink());
        assert!(!web_modules.join("ui").is_symlink());
        assert!(!store.join("ms@2.1.3").exists());
        Ok(())
    }
}
