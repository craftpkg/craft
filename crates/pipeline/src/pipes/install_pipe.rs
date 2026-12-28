use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use contract::{Context, LockfileError, Pipeline, Result};
use futures::stream::{self, StreamExt};
use lockfile::{Lockfile, ROOT_IMPORTER};
use package::{
    DependencySpec, InstallPackage, PackageJson, Workspace, is_invalid_name, validate_name,
};
use resolver::{
    ArtifactSource, DependencyKind, Edge, EdgeTarget, GraphImporter, NodeId, PeerDependency,
    RecordedDependencies, Release, ResolutionGraph, ResolvedArtifact, ResolvedNode, Resolver,
    has_conflicting_peers,
};

use super::peers::resolve_peers;
use tarball::gzip::unzip;
use tokio::sync::Mutex;

const DEPENDENCY_CONCURRENCY: usize = 10;

type RequestSlot = Arc<Mutex<Option<NodeId>>>;

/// A package, and the locked release that answered for its dependencies. That is the package itself,
/// except for a local one that craft.lock has at another path: requests can then name different
/// releases, or none. Each is walked, and [`preferred_walks`] picks one, so that the result doesn't
/// depend on which request came first.
type Walk = (NodeId, Release);

/// One package to install for, and the direct dependencies to resolve for it.
#[derive(Debug, Clone)]
pub struct ImporterRequest {
    /// Its directory relative to the workspace root, `.` for the root itself.
    pub id: String,
    /// The same directory as an absolute path.
    pub dir: PathBuf,
    pub manifest: PackageJson,
    pub packages: Vec<InstallPackage>,
}

pub struct InstallPipe {
    workspace: Workspace,
    importers: Vec<ImporterRequest>,
    context: Context,
    resolver: Resolver,
    /// Whether only the dependencies left out keep the versions of a peer apart. craft.lock is right
    /// then, and `craft install` wouldn't change it.
    has_omitted_providers: bool,
    // One slot per distinct request, lock use included; it holds the node that request resolved to.
    requests: Mutex<HashMap<String, RequestSlot>>,
    // Walks already started, so each version is downloaded and walked once.
    claimed_walks: Mutex<HashSet<Walk>>,
    walked: Mutex<BTreeMap<Walk, ResolvedNode>>,
}

impl InstallPipe {
    /// Installs for `importers`, whose ids are packages of `workspace`.
    pub fn new(context: &Context, workspace: &Workspace, importers: Vec<ImporterRequest>) -> Self {
        Self {
            workspace: workspace.clone(),
            importers,
            context: context.clone(),
            resolver: Resolver::new(context),
            has_omitted_providers: false,
            requests: Mutex::new(HashMap::new()),
            claimed_walks: Mutex::new(HashSet::new()),
            walked: Mutex::new(BTreeMap::new()),
        }
    }

    /// Resolves against `lockfile` first, so locked versions need no registry metadata. The
    /// packages under the `refreshed` keys answer only the requests that name their key.
    pub fn with_lockfile(
        mut self,
        lockfile: Option<&Lockfile>,
        refreshed: &BTreeSet<String>,
    ) -> Self {
        if let Some(lockfile) = lockfile {
            let installed = installed_part(lockfile, &self.importers);
            let is_partial = installed != *lockfile;
            self.has_omitted_providers = is_partial && !has_conflicting_peers(lockfile);
            let requested = self
                .importers
                .iter()
                .flat_map(|importer| &importer.packages);
            self.resolver = self
                .resolver
                .with_lockfile(lockfile, &installed, refreshed)
                .accepting_fresh(requested);
        }
        self
    }

    /// Lets every tarball in the lockfile have new contents, whichever importer needs it. Those that
    /// aren't refreshed or asked for afresh keep the locked ones where that needs no download.
    pub fn accepting_new_tarballs(mut self) -> Self {
        self.resolver = self.resolver.accepting_new_tarballs();
        self
    }

    /// Resolves only from the lockfile; anything it doesn't record is an error.
    pub fn frozen(mut self) -> Self {
        self.resolver = self.resolver.frozen();
        self
    }

    /// Resolves the graph, then leaks the pipe instead of dropping it: the command exits soon
    /// after, and freeing every parsed packument one by one takes about a second on large trees.
    pub async fn into_graph(self) -> Result<ResolutionGraph> {
        let graph = self.run().await;
        std::mem::forget(self);
        graph
    }

    /// An importer's own dependency with the importer's id; `None` for an optional one that can't
    /// be resolved.
    async fn direct_edge(
        &self,
        importer: &ImporterRequest,
        package: &InstallPackage,
    ) -> Result<Option<(String, Edge)>> {
        let is_root = importer.id == ROOT_IMPORTER;
        let target = match self.resolve_direct(importer, package).await {
            Ok(target) => target,
            Err(error) if package.is_optional && !is_never_skipped(&error) => {
                let dependent = if is_root {
                    String::new()
                } else {
                    format!(" of {}", importer.id)
                };
                self.context.reporter.warn(format!(
                    "skipping optional dependency {package}{dependent}: {error:#}"
                ));
                return Ok(None);
            }
            Err(error) if is_root => return Err(error),
            Err(error) => {
                return Err(updated_in(&importer.id, error)
                    .context(format!("could not install {}", importer.id)));
            }
        };
        let kind = if package.is_optional {
            DependencyKind::Optional
        } else if package.is_dev {
            DependencyKind::Development
        } else {
            DependencyKind::Production
        };
        let edge = Edge {
            name: package.name.clone(),
            spec: package.version.clone(),
            target,
            kind,
        };
        Ok(Some((importer.id.clone(), edge)))
    }

    /// Resolves one of an importer's own dependencies: to another workspace package when the spec
    /// links to it, otherwise through the resolver.
    async fn resolve_direct(
        &self,
        importer: &ImporterRequest,
        package: &InstallPackage,
    ) -> Result<EdgeTarget> {
        if let Some(dir) = self.local_target(importer, package)? {
            return Ok(EdgeTarget::Importer(dir));
        }
        let package = if is_relative_location(package) {
            &package.clone().with_base_dir(importer.dir.clone())
        } else {
            package
        };
        let node_id = self.resolve_package(package, &[]).await?;
        Ok(EdgeTarget::Package(node_id))
    }

    fn local_target(
        &self,
        importer: &ImporterRequest,
        package: &InstallPackage,
    ) -> Result<Option<String>> {
        let Some(spec) = &package.version else {
            return Ok(None);
        };
        let from = self
            .workspace
            .packages
            .get(&importer.id)
            .with_context(|| format!("{} is not a package in this workspace", importer.id))?;
        let target = self.workspace.local_target(from, &package.name, spec)?;
        Ok(target.map(|target| target.dir.clone()))
    }

    // async_recursion marks the boxed future it returns `#[must_use]` a second time.
    #[allow(clippy::double_must_use)]
    #[async_recursion::async_recursion]
    async fn resolve_package(
        &self,
        package: &InstallPackage,
        ancestry: &[NodeId],
    ) -> Result<NodeId> {
        let slot = {
            let mut requests = self.requests.lock().await;
            requests.entry(package.to_cache_key()).or_default().clone()
        };

        let mut resolved = slot.lock().await;
        if let Some(node_id) = resolved.as_ref() {
            return Ok(node_id.clone());
        }

        debug::info!("Resolving package: {package:?}");
        let artifact = self
            .resolver
            .resolve(package)
            .await
            .with_context(|| failure_message(package, ancestry))?;
        let is_link = matches!(artifact.source, ArtifactSource::Link { .. });
        let is_named_after_itself = package.version.is_none();
        if !is_link || is_named_after_itself {
            validate_name(&artifact.name).with_context(|| failure_message(package, ancestry))?;
        }
        let node_id = artifact.node_id();
        *resolved = Some(node_id.clone());
        // Released before recursing so cyclic dependencies find this node instead of waiting on it.
        drop(resolved);

        let release = self.resolver.locked_release(&artifact, package);
        let walk = (node_id.clone(), release);
        let is_first_request = self.claimed_walks.lock().await.insert(walk.clone());
        if !is_first_request {
            return Ok(node_id);
        }

        let is_supported = artifact.platform.supports(&self.context.platform);
        if !is_supported {
            debug::info!("Not fetching {node_id}: not for {}", self.context.platform);
            let node = ResolvedNode {
                artifact,
                dependencies: Vec::new(),
                peers: Vec::new(),
            };
            self.record(walk, node).await;
            return Ok(node_id);
        }

        let artifact = self
            .fetch(artifact)
            .await
            .with_context(|| failure_message(package, ancestry))?;
        if let Some(manifest) = artifact.package.as_ref().filter(|_| !is_link) {
            manifest.validate_dependency_names(node_id.as_str())?;
        }
        let ancestry = [ancestry, std::slice::from_ref(&node_id)].concat();
        let recorded = self
            .resolver
            .recorded_dependencies(&walk.1)
            .unwrap_or_default();
        let dependencies = self
            .resolve_dependencies(&artifact, &recorded, &ancestry)
            .await?;
        let peers = self
            .resolve_peer_candidates(&artifact, &dependencies, &recorded, &ancestry)
            .await?;

        let node = ResolvedNode {
            artifact,
            dependencies,
            peers,
        };
        self.record(walk, node).await;
        Ok(node_id)
    }

    /// Records the package's peers and resolves each required one on its own, so it can be
    /// installed when nothing above the package provides it. A peer the package also lists as a
    /// dependency is just that dependency. A candidate that fails to resolve is not an error,
    /// unless it is never skipped: the peer is usually provided.
    async fn resolve_peer_candidates(
        &self,
        artifact: &ResolvedArtifact,
        dependencies: &[Edge],
        recorded: &RecordedDependencies,
        ancestry: &[NodeId],
    ) -> Result<Vec<PeerDependency>> {
        let Some(manifest) = &artifact.package else {
            return Ok(Vec::new());
        };
        let is_link = matches!(artifact.source, ArtifactSource::Link { .. });
        if is_link {
            return Ok(Vec::new());
        }

        let declared = manifest
            .peer_dependencies()
            .into_iter()
            .filter(|peer| !dependencies.iter().any(|edge| edge.name == peer.name));
        let resolved = declared.map(|peer| async move {
            let candidate = if peer.optional {
                None
            } else {
                let package =
                    InstallPackage::new(peer.name.clone(), Some(peer.range.clone()), false);
                let package = match recorded.peers.get(&peer.name) {
                    Some(keys) => self.resolver.with_recorded_peer(package, keys),
                    None => package,
                };
                match self.resolve_package(&package, ancestry).await {
                    Ok(node_id) => Some(node_id),
                    Err(error) if is_never_skipped(&error) => return Err(error),
                    Err(error) => {
                        debug::warning!(
                            "Peer {} of {} not resolvable: {error:#}",
                            peer.name,
                            artifact.name
                        );
                        None
                    }
                }
            };
            Ok(PeerDependency {
                name: peer.name,
                range: peer.range,
                optional: peer.optional,
                candidate,
            })
        });
        let peers: Vec<Result<PeerDependency>> = stream::iter(resolved)
            .buffered(DEPENDENCY_CONCURRENCY)
            .collect()
            .await;
        all_resolved(peers)
    }

    fn warn_about_conflicting_peers(&self, walks: &BTreeMap<NodeId, (Release, ResolvedNode)>) {
        for (release, node) in walks.values() {
            for peer in &node.peers {
                let artifact = &node.artifact;
                let versions = self.resolver.conflicting_peer_versions(release, &peer.name);
                let installed = peer.candidate.as_ref().and_then(|id| walks.get(id));
                let Some((_, installed)) = installed.filter(|_| !versions.is_empty()) else {
                    continue;
                };
                let hint = if self.has_omitted_providers {
                    format!("add {} to `dependencies` to choose one", peer.name)
                } else {
                    "run `craft install` to update it".to_string()
                };
                self.context.reporter.warn(format!(
                    "craft.lock has several versions of peer {} for {}@{}: {}; installing {} for \
                     all, {hint}",
                    peer.name,
                    artifact.name,
                    artifact.version,
                    versions.join(", "),
                    installed.artifact.label_for(&peer.name)
                ));
            }
        }
    }

    async fn record(&self, walk: Walk, node: ResolvedNode) {
        let mut walked = self.walked.lock().await;
        walked.insert(walk, node);
        let count = walked.len();
        let noun = if count == 1 { "package" } else { "packages" };
        self.context
            .reporter
            .status(format!("Resolving dependencies… {count} {noun}"));
    }

    /// Downloads and extracts a registry package into the store; other sources are
    /// materialized while resolving. A package resolved from craft.lock arrives without its
    /// manifest, which is then read from the extracted package.
    async fn fetch(&self, mut artifact: ResolvedArtifact) -> Result<ResolvedArtifact> {
        let is_registry_package = matches!(artifact.source, ArtifactSource::Registry { .. });
        if !is_registry_package {
            return Ok(artifact);
        }

        let package_dir = artifact.package_dir(&self.context);
        if !package_dir.exists() {
            let download_artifact = self.resolver.download(&artifact).await?;
            let extracted = unzip(download_artifact.path.clone(), package_dir.clone()).await;
            let _ = tokio::fs::remove_file(&download_artifact.path).await;
            extracted?;
        }

        if artifact.package.is_none() {
            artifact.package =
                Some(PackageJson::from_file(&package_dir.join("package.json")).await?);
        }
        Ok(artifact)
    }

    async fn resolve_dependencies(
        &self,
        artifact: &ResolvedArtifact,
        recorded: &RecordedDependencies,
        ancestry: &[NodeId],
    ) -> Result<Vec<Edge>> {
        let is_link = matches!(artifact.source, ArtifactSource::Link { .. });
        if is_link {
            return Ok(Vec::new());
        }
        let Some(manifest) = &artifact.package else {
            return Ok(Vec::new());
        };
        let mut declared: BTreeMap<String, (String, DependencyKind)> = manifest
            .dependencies
            .iter()
            .flatten()
            .map(|(name, spec)| (name.clone(), (spec.clone(), DependencyKind::Production)))
            .collect();
        for (name, spec) in manifest.optional_dependencies() {
            declared.insert(name, (spec, DependencyKind::Optional));
        }
        let base_dir = &dependency_base_dir(artifact, &self.context);
        debug::info!(
            "Resolving dependencies for {}: {:?}",
            artifact.name,
            declared
        );

        let results: Vec<Result<Option<Edge>>> = stream::iter(declared)
            .map(|(name, (spec, kind))| async move {
                let package = InstallPackage::new(name.clone(), Some(spec.clone()), false)
                    .with_base_dir(base_dir.clone());
                let package = match recorded.dependencies.get(&name) {
                    Some(key) => package.recorded(key),
                    None => package,
                };
                let target = match self.resolve_package(&package, ancestry).await {
                    Ok(target) => target,
                    Err(error) if is_never_skipped(&error) => return Err(error),
                    Err(error) if kind == DependencyKind::Optional => {
                        self.context.reporter.warn(format!(
                            "skipping optional dependency {package} of {}: {error:#}",
                            artifact.name
                        ));
                        return Ok(None);
                    }
                    Err(error) => return Err(error),
                };
                Ok(Some(Edge {
                    name,
                    spec: Some(spec),
                    target: EdgeTarget::Package(target),
                    kind,
                }))
            })
            .buffer_unordered(DEPENDENCY_CONCURRENCY)
            .collect()
            .await;

        let mut edges: Vec<Edge> = all_resolved(results)?.into_iter().flatten().collect();
        edges.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(edges)
    }
}

impl Pipeline<ResolutionGraph> for InstallPipe {
    async fn run(&self) -> Result<ResolutionGraph> {
        for importer in &self.importers {
            debug::trace!("Installing for {}: {:?}", importer.id, importer.packages);
            validate_names(importer)?;
        }

        // Calculate concurrency limit: CPU cores * 2, with a minimum of 2
        let concurrency = std::thread::available_parallelism()
            .map(|n| n.get() * 2)
            .unwrap_or(4)
            .max(2);

        debug::trace!(
            "Processing packages with concurrency limit: {}",
            concurrency
        );

        let requests: Vec<_> = self
            .importers
            .iter()
            .flat_map(|importer| {
                importer
                    .packages
                    .iter()
                    .map(move |package| (importer, package))
            })
            .map(|(importer, package)| self.direct_edge(importer, package))
            .collect();
        let results: Vec<Result<Option<(String, Edge)>>> =
            stream::iter(requests).buffered(concurrency).collect().await;

        let edges = all_resolved(results)?;
        let walks = preferred_walks(self.walked.lock().await.clone());
        self.warn_about_conflicting_peers(&walks);
        let nodes: BTreeMap<NodeId, ResolvedNode> = walks
            .into_iter()
            .map(|(node_id, (_, node))| (node_id, node))
            .collect();
        let mut dependencies: HashMap<String, Vec<Edge>> = HashMap::new();
        for (importer_id, mut edge) in edges.into_iter().flatten() {
            name_bare_location(&mut edge, &nodes);
            dependencies.entry(importer_id).or_default().push(edge);
        }
        let importers = self
            .importers
            .iter()
            .map(|importer| {
                let graph_importer = GraphImporter {
                    dir: importer.dir.clone(),
                    manifest: importer.manifest.clone(),
                    dependencies: dependencies.remove(&importer.id).unwrap_or_default(),
                };
                (importer.id.clone(), graph_importer)
            })
            .collect();

        let resolved = resolve_peers(&ResolutionGraph { importers, nodes })?;
        for warning in &resolved.warnings {
            self.context.reporter.warn(warning);
        }
        Ok(resolved.graph)
    }
}

/// The part of `lockfile` that installing for `importers` needs, without the dev dependencies that a
/// production install leaves out.
pub fn installed_part(lockfile: &Lockfile, importers: &[ImporterRequest]) -> Lockfile {
    let requested: HashSet<(&str, &str)> = importers
        .iter()
        .flat_map(|importer| {
            let packages = importer.packages.iter();
            packages.map(|package| (importer.id.as_str(), package.name.as_str()))
        })
        .collect();
    let mut installed = lockfile.clone();
    installed.retain_dependencies(|importer, name| requested.contains(&(importer, name)));
    installed
}

/// One walk per package: the first of those with a locked release at another path, else its own,
/// which had no recorded dependencies then.
fn preferred_walks<T>(walked: BTreeMap<Walk, T>) -> BTreeMap<NodeId, (Release, T)> {
    let mut preferred: BTreeMap<NodeId, (Release, T)> = BTreeMap::new();
    for ((node_id, release), node) in walked {
        let is_replaced = preferred
            .get(&node_id)
            .is_none_or(|((locked_id, _), _)| *locked_id == node_id);
        if is_replaced {
            preferred.insert(node_id, (release, node));
        }
    }
    preferred
}

fn validate_names(importer: &ImporterRequest) -> Result<()> {
    let listed_by = match importer.id.as_str() {
        ROOT_IMPORTER => "package.json".to_string(),
        id => format!("{id}/package.json"),
    };
    importer.manifest.validate_dependency_names(&listed_by)?;
    for package in &importer.packages {
        package.validate_name(&listed_by)?;
    }
    Ok(())
}

/// Every result, or an error. One that is never skipped is reported ahead of any other failure,
/// which could otherwise pass for a reason to skip an optional package.
fn all_resolved<T>(results: Vec<Result<T>>) -> Result<Vec<T>> {
    let (resolved, mut errors): (Vec<_>, Vec<_>) =
        results.into_iter().partition(|result| result.is_ok());
    let never_skipped = errors
        .iter()
        .position(|error| error.as_ref().is_err_and(is_never_skipped));
    if let Some(position) = never_skipped {
        errors.swap(0, position);
    }
    errors.into_iter().take(1).chain(resolved).collect()
}

/// Whether an error fails the install even below an optional dependency or an unused peer.
fn is_never_skipped(error: &anyhow::Error) -> bool {
    let is_lockfile_broken = matches!(
        error.downcast_ref(),
        Some(
            LockfileError::EntryLost { .. }
                | LockfileError::TarballChanged { .. }
                | LockfileError::DifferentHashes { .. }
                | LockfileError::UnreadableHash { .. }
                | LockfileError::TarballIsDirectory { .. }
        )
    );
    is_lockfile_broken || is_invalid_name(error)
}

/// `error` with the workspace package `importer` as where to run the update it suggests.
fn updated_in(importer: &str, mut error: anyhow::Error) -> anyhow::Error {
    let hint = error
        .downcast_mut()
        .and_then(LockfileError::update_hint_mut);
    if let Some(hint) = hint {
        hint.run_in(importer);
    }
    error
}

fn failure_message(package: &InstallPackage, ancestry: &[NodeId]) -> String {
    if ancestry.is_empty() {
        return format!("failed to install {package}");
    }

    let chain = ancestry
        .iter()
        .map(NodeId::to_string)
        .collect::<Vec<_>>()
        .join(" > ");
    format!("failed to install {package} (required by {chain})")
}

/// Where a package's relative `file:` and `link:` dependencies point from: the source directory
/// for local packages, the extracted package otherwise.
fn dependency_base_dir(artifact: &ResolvedArtifact, context: &Context) -> PathBuf {
    match &artifact.source {
        ArtifactSource::Directory { path } | ArtifactSource::Link { path } => path.clone(),
        _ => artifact.package_dir(context),
    }
}

/// Whether the spec is a `file:` or `link:` path that depends on which package.json lists it.
fn is_relative_location(package: &InstallPackage) -> bool {
    match DependencySpec::parse(&package.name, package.version.as_deref()) {
        Ok(DependencySpec::File { path, .. } | DependencySpec::Link { path, .. }) => {
            let is_in_home = path.starts_with("~/");
            !is_in_home && Path::new(&path).is_relative()
        }
        _ => false,
    }
}

/// `craft add ./libs/x` requests the path itself; the dependency is named after the package
/// found there and keeps the location as its spec.
fn name_bare_location(edge: &mut Edge, nodes: &BTreeMap<NodeId, ResolvedNode>) {
    if edge.spec.is_some() {
        return;
    }
    let location = DependencySpec::parse(&edge.name, None)
        .ok()
        .and_then(|spec| spec.location_spec());
    let node = edge.target.package().and_then(|id| nodes.get(id));
    let (Some(location), Some(node)) = (location, node) else {
        return;
    };

    edge.name = node.artifact.name.clone();
    edge.spec = Some(location);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_a_package_found_at_another_path_in_the_lockfile_is_preferred() {
        let id = |path: &str| NodeId::new("lib", path);
        let walk = |here: &str, locked: &str| {
            let release = (id(locked), "1.0.0".to_string());
            ((id(here), release), locked.to_string())
        };
        let walked = BTreeMap::from([
            walk("file:/m/lib", "file:/m/lib"),
            walk("file:/m/lib", "file:/z/lib"),
            walk("file:/m/lib", "file:/y/lib"),
            walk("file:/a/lib", "file:/a/lib"),
            walk("file:/a/lib", "file:/z/lib"),
            walk("file:/b/lib", "file:/b/lib"),
        ]);

        let preferred: Vec<(NodeId, String)> = preferred_walks(walked)
            .into_iter()
            .map(|(node_id, (_, locked))| (node_id, locked))
            .collect();

        assert_eq!(
            preferred,
            [
                (id("file:/a/lib"), "file:/z/lib".to_string()),
                (id("file:/b/lib"), "file:/b/lib".to_string()),
                (id("file:/m/lib"), "file:/y/lib".to_string()),
            ]
        );
    }
}
