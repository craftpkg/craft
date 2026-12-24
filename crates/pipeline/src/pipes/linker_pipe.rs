use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use anyhow::Context as _;
use contract::{Context, Pipeline, PlatformError, Result};
use fsutil::Protection;
use futures::stream::{self, StreamExt};
use lockfile::ROOT_IMPORTER;
use node_semver::Version;
use package::PackageJson;
use resolver::{
    ArtifactSource, DependencyKind, Edge, EdgeTarget, GraphImporter, NodeId, ResolutionGraph,
    ResolvedNode,
};

use super::bin_modes::OwnFiles;
use super::bins::package_bins;
use super::prune::{KeptLinks, prune_to_graph};
use super::real_paths::RealPaths;
use super::virtual_store::{VIRTUAL_STORE_DIR, VirtualStore, entry_name, forget_installed_state};

const LINK_CONCURRENCY: usize = 16;
const COPY_EXCLUDED: [&str; 2] = ["node_modules", ".git"];

/// Lays the graph out: every package in the virtual store of the root's `node_modules`
/// (`.craft/<entry>/node_modules/<name>`) with its dependencies linked beside it, every package
/// name hoisted once into `.craft/node_modules`, and each importer's own dependencies linked at
/// the top of its `node_modules`. Whatever the graph no longer contains is pruned. Nothing
/// outside the project or workspace is written. The record of what is installed is removed first;
/// the command writes it again once everything succeeded.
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
    async fn link_dependencies(
        &self,
        node_id: &NodeId,
        node: &ResolvedNode,
        paths: &RealPaths,
    ) -> Result<()> {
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
            self.link_edge(edge, &modules_dir, paths).await?;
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
    async fn link_edge(&self, edge: &Edge, modules_dir: &Path, paths: &RealPaths) -> Result<()> {
        let link = modules_dir.join(&edge.name);
        match &edge.target {
            EdgeTarget::Package(id) => self.link_package(id, &link, paths).await,
            EdgeTarget::Importer(id) => link_dir(&self.importer(id)?.dir, &link, paths).await,
        }
    }

    /// The one package per name to hoist: the root's own dependency when it has one, otherwise the
    /// highest version in the graph.
    fn hoisted(&self) -> BTreeMap<&str, &NodeId> {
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

        hoisted.retain(|_, id| self.graph.node(id).is_ok_and(|node| self.supports(node)));
        hoisted
    }

    /// Links the `hoisted` packages into `.craft/node_modules`.
    async fn hoist(&self, hoisted: &BTreeMap<&str, &NodeId>, paths: &RealPaths) -> Result<()> {
        let hoist_dir = &self.store.hoist_dir();
        let links: Vec<_> =
            hoisted
                .iter()
                .map(|(name, id)| async move {
                    self.link_package(id, &hoist_dir.join(name), paths).await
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
            let Some((package_name, manifest)) = self.bin_owner(edge)? else {
                continue;
            };
            let package_dir = node_modules.join(&edge.name);
            let bins = package_bins(package_name, manifest, &package_dir);
            if bins.is_empty() {
                continue;
            }
            let (own_files, label) = match &edge.target {
                EdgeTarget::Package(_) => (OwnFiles::of_package(&package_dir).await, package_name),
                EdgeTarget::Importer(id) => (
                    OwnFiles::of_member(&self.context, &package_dir).await,
                    manifest.name.as_deref().unwrap_or(id),
                ),
            };

            for (bin_name, bin_path) in bins {
                if let Some(owner) = owners.get(&bin_name) {
                    self.context.reporter.warn(format!(
                        "bin {bin_name} of {} conflicts with {owner}; keeping {owner}'s",
                        edge.name
                    ));
                    continue;
                }

                let source = package_dir.join(&bin_path);
                fsutil::link_bin(&source, &bin_dir.join(&bin_name)).await?;
                own_files
                    .make_executable(&self.context, label, &bin_name, &source)
                    .await;
                debug::info!("Linked bin {} -> {:?}", bin_name, source);
                owners.insert(bin_name, &edge.name);
            }
        }
        Ok(())
    }

    /// The name and manifest that decide the bins of what `edge` resolved to; `None` when it isn't
    /// installed here or has no manifest.
    fn bin_owner<'a>(&'a self, edge: &'a Edge) -> Result<Option<(&'a str, &'a PackageJson)>> {
        let id = match &edge.target {
            EdgeTarget::Package(id) => id,
            EdgeTarget::Importer(id) => {
                let manifest = &self.importer(id)?.manifest;
                let name = manifest.name.as_deref().unwrap_or(&edge.name);
                return Ok(Some((name, manifest)));
            }
        };
        let node = self.graph.node(id)?;
        if !self.supports(node) {
            return Ok(None);
        }
        let artifact = &node.artifact;
        let manifest = artifact.package.as_ref();
        Ok(manifest.map(|manifest| (artifact.name.as_str(), manifest)))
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

    fn importer(&self, id: &str) -> Result<&GraphImporter> {
        self.graph
            .importers
            .get(id)
            .with_context(|| format!("workspace package {id} is missing from the resolution graph"))
    }

    fn version_of(&self, id: &NodeId) -> Option<Version> {
        let artifact = &self.graph.nodes.get(id)?.artifact;
        Version::parse(&artifact.version).ok()
    }

    /// Links to a package's virtual store entry, or to a `link:` target, always absolutely.
    async fn link_package(&self, id: &NodeId, link: &Path, paths: &RealPaths) -> Result<()> {
        let node = self.graph.node(id)?;
        if let ArtifactSource::Link { path } = &node.artifact.source {
            fsutil::force_symlink_dir(path, link).await?;
            debug::info!("Linked {:?} -> {:?}", link, path);
            return Ok(());
        }
        link_dir(&self.store.package_dir(id, &node.artifact), link, paths).await
    }

    /// Makes deleting the user's own folders an error: the importers, and what `file:` and `link:`
    /// dependencies point at.
    fn protect_sources(&self) {
        for (id, importer) in &self.graph.importers {
            protect_importer(id, &importer.dir);
        }
        for node in self.graph.nodes.values() {
            match &node.artifact.source {
                ArtifactSource::Directory { path } | ArtifactSource::Link { path } => {
                    fsutil::protect(path, Protection::Contents);
                }
                _ => {}
            }
        }
    }

    /// Makes sure every package has a `node_modules` of its own: when one is a symlink to another's,
    /// each install would prune what the other needs. The root's may be a symlink elsewhere, but
    /// not to source folders.
    async fn prepare_node_modules(&self) -> Result<()> {
        let root_node_modules = &self.context.root_node_modules();
        let members = self
            .graph
            .importers
            .iter()
            .filter(|(id, _)| *id != ROOT_IMPORTER)
            .map(|(_, importer)| importer.dir.join("node_modules"));
        let mut members_real = HashSet::new();
        for node_modules in members {
            if node_modules.is_symlink() {
                fsutil::remove_entry(&node_modules).await?;
            } else if let Ok(real) = tokio::fs::canonicalize(&node_modules).await {
                members_real.insert(real);
            }
        }

        if !root_node_modules.is_symlink() {
            return Ok(());
        }
        let Ok(real) = tokio::fs::canonicalize(root_node_modules).await else {
            return Ok(());
        };
        if members_real.contains(&real) {
            fsutil::remove_entry(root_node_modules).await?;
            return Ok(());
        }
        fsutil::check_removable(&real).context("node_modules is a symlink to a source folder")
    }
}

impl Pipeline<()> for LinkerPipe {
    async fn run(&self) -> Result<()> {
        self.protect_sources();
        self.prepare_node_modules().await?;
        let root_node_modules = &self.context.root_node_modules();
        forget_installed_state(root_node_modules).await?;
        let is_store_fresh = !root_node_modules.exists();
        let mut previously_linked = Vec::new();
        for (id, importer) in &self.graph.importers {
            let node_modules = importer.dir.join("node_modules");
            if node_modules.exists() {
                let names = importer.dependencies.iter().map(|edge| edge.name.clone());
                previously_linked.push(KeptLinks {
                    names: names.collect(),
                    node_modules: node_modules.clone(),
                });
            }
            let needs_node_modules = id == ROOT_IMPORTER || !importer.dependencies.is_empty();
            if needs_node_modules {
                fsutil::ensure_dir(&node_modules).await?;
            }
        }
        fsutil::ensure_real_dir(&root_node_modules.join(VIRTUAL_STORE_DIR)).await?;
        let importers = self.graph.importers.values();
        let importer_dirs: Vec<&Path> = importers.map(|importer| importer.dir.as_path()).collect();
        let paths = &RealPaths::read(&self.context.root, root_node_modules, &importer_dirs).await?;
        self.context
            .reporter
            .status(format!("Linking {} packages", self.graph.nodes.len()));
        let nodes = &self.graph.nodes;
        let mut direct_dependencies = Vec::new();
        for (id, importer) in &self.graph.importers {
            let dependent = if id == ROOT_IMPORTER {
                "the project"
            } else {
                id
            };
            for edge in &importer.dependencies {
                if self.is_installable(edge, dependent)? {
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
            .map(|(id, node)| self.link_dependencies(id, node, paths))
            .collect();
        let direct_links: Vec<_> = direct_dependencies
            .iter()
            .map(|(edge, node_modules)| self.link_edge(edge, node_modules, paths))
            .collect();
        let hoisted = self.hoisted();
        let links = async {
            run_all(dependency_links).await?;
            self.hoist(&hoisted, paths).await?;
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
        let hoisted = hoisted.into_keys().map(str::to_string).collect();
        prune_to_graph(root_node_modules, &previously_linked, &entries, &hoisted)
            .await
            .context("failed to prune node_modules")
    }
}

/// Protects a workspace package's folder. In the root's, only the packages in it need protecting
/// from what is done through `node_modules`, which may be a symlink to another folder of the root.
pub fn protect_importer(id: &str, dir: &Path) {
    let protection = if id == ROOT_IMPORTER {
        Protection::Folder
    } else {
        Protection::Contents
    };
    fsutil::protect(dir, protection);
}

async fn link_dir(target: &Path, link: &Path, paths: &RealPaths) -> Result<()> {
    let text = paths.link_text(target, link);
    fsutil::force_symlink_dir(&text, link).await?;
    debug::info!("Linked {:?} -> {:?}", link, text);
    Ok(())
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
    use resolver::ResolvedArtifact;
    use std::fs::File;
    use std::io::Write;
    use std::path::PathBuf;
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
