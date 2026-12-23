use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;

use anyhow::Context as _;
use contract::{PeerError, Result};
use lockfile::ROOT_IMPORTER;
use node_semver::{Range, Version};
use resolver::{
    DependencyKind, Edge, EdgeTarget, GraphImporter, NodeId, PeerDependency, ResolutionGraph,
    ResolvedNode,
};

use super::importer_peers::ImporterPeers;
use super::instance_ids::InstanceIds;

/// How often a package may be nested among its own peers, and among the packages being built,
/// before it is taken for an endless loop. Random graphs whose nesting ends stay at 5 or less.
const MAX_REPEATS: usize = 8;
/// Ids can double with every turn of a loop, so once one is this long fewer turns are allowed.
const LONG_ID: usize = 1024 * 1024;
const MAX_REPEATS_IN_LONG_ID: usize = MAX_REPEATS / 2;
/// Resolving recurses, taking about 8 KiB per level of dependencies in a debug build. The 1 or
/// 2 MiB that threads get on some platforms would overflow at a few hundred levels.
const STACK_SIZE: usize = 128 * 1024 * 1024;

pub(crate) struct PeerResolution {
    pub graph: ResolutionGraph,
    pub warnings: Vec<String>,
}

/// Rewrites the graph so every package sees its peers. A package's peer resolves from its
/// parent's `node_modules` — the parent's dependencies and the parent's own peers — falling back
/// to the dependencies of the importer that leads to it, and to the peer's own resolution when
/// nobody provides it. A package whose peers resolve differently in two places becomes two
/// instances, identified as `<id>_<peer id>…`, so each gets its own virtual store entry.
///
/// What is below a package depends on its own dependencies, its resolved peers, and the peers
/// that packages further down take from the importer. With several importers an instance id
/// covers all three, so two importers share an instance only when nothing below it differs. It
/// covers nothing else, so that installing the same tree again gives the same ids.
/// With a lone importer the last part is the same everywhere, and ids leave it out.
///
/// Some packages that need each other both as dependencies and as peers have no finite set of
/// instances; those are an error.
pub(crate) fn resolve_peers(graph: &ResolutionGraph) -> Result<PeerResolution> {
    std::thread::scope(|scope| {
        let resolving = std::thread::Builder::new()
            .stack_size(STACK_SIZE)
            .spawn_scoped(scope, || resolve(graph))
            .context("failed to start resolving peers")?;
        resolving
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

fn resolve(graph: &ResolutionGraph) -> Result<PeerResolution> {
    let has_several_importers = graph.importers.len() > 1;
    let mut resolver = PeerResolver {
        source: graph,
        shared: has_several_importers.then(|| SharedInstances {
            importer_peers: ImporterPeers::new(graph),
            ids: InstanceIds::default(),
            importer: ROOT_IMPORTER,
        }),
        instances: BTreeMap::new(),
        in_progress: HashSet::new(),
        building: Vec::new(),
        resolving: HashSet::new(),
        warnings: BTreeSet::new(),
        next_scope_id: 0,
    };
    let importers = graph
        .importers
        .iter()
        .map(|(id, importer)| Ok((id.clone(), resolver.importer(id, importer)?)))
        .collect::<Result<_>>()?;

    let resolved = ResolutionGraph {
        importers,
        nodes: resolver.instances,
    };
    let root = graph
        .importers
        .get(ROOT_IMPORTER)
        .map_or(Path::new(""), |importer| &importer.dir);
    Ok(PeerResolution {
        graph: match resolver.shared {
            Some(shared) => shared.ids.finish(graph, resolved, root),
            None => resolved,
        },
        warnings: resolver.warnings.into_iter().collect(),
    })
}

struct PeerResolver<'g> {
    source: &'g ResolutionGraph,
    /// Only with several importers. A single project keeps the ids it always had, since they are
    /// written to its lockfile.
    shared: Option<SharedInstances<'g>>,
    instances: BTreeMap<NodeId, ResolvedNode>,
    in_progress: HashSet<NodeId>,
    /// The packages being built, outermost first.
    building: Vec<NodeId>,
    /// `(scope, name)` pairs whose instance is being worked out, to stop siblings that are each
    /// other's peers from recursing forever.
    resolving: HashSet<(usize, String)>,
    warnings: BTreeSet<String>,
    next_scope_id: usize,
}

/// What naming instances takes when several importers share them.
struct SharedInstances<'g> {
    importer_peers: ImporterPeers<'g>,
    ids: InstanceIds<'g>,
    /// The importer being resolved.
    importer: &'g str,
}

/// One `node_modules` directory: the owner's dependency edges and its resolved peers.
struct Scope<'g> {
    id: usize,
    dependencies: &'g [Edge],
    peers: BTreeMap<String, ResolvedPeer>,
}

#[derive(Clone)]
struct ResolvedPeer {
    target: EdgeTarget,
    /// `None` for a workspace package without one, which satisfies any range.
    version: Option<String>,
    /// `None` for a workspace package, whose peers are its own business.
    chain: Option<Rc<PeerChain>>,
}

/// The longest run of peers of peers in an instance's id, starting with the package itself.
struct PeerChain {
    package: NodeId,
    length: usize,
    next: Option<Rc<PeerChain>>,
}

impl PeerChain {
    fn new(package: &NodeId, peers: &BTreeMap<String, ResolvedPeer>) -> Self {
        let chains = peers.values().filter_map(|peer| peer.chain.as_ref());
        let next = chains.max_by_key(|chain| chain.length).cloned();
        Self {
            package: package.clone(),
            length: next.as_ref().map_or(0, |chain| chain.length) + 1,
            next,
        }
    }

    fn packages(&self) -> impl Iterator<Item = &NodeId> {
        std::iter::successors(Some(self), |chain| chain.next.as_deref()).map(|chain| &chain.package)
    }

    /// How often the package turns up among its own peers' peers, itself included.
    fn repeats(&self) -> usize {
        self.packages().filter(|id| **id == self.package).count()
    }
}

impl<'g> PeerResolver<'g> {
    /// The importer with each dependency pointing at its instance, its own dependencies being
    /// where packages below it find peers their parents don't provide.
    fn importer(&mut self, id: &'g str, importer: &'g GraphImporter) -> Result<GraphImporter> {
        if let Some(shared) = &mut self.shared {
            shared.importer = id;
        }
        let scope = self.new_scope(&importer.dependencies, BTreeMap::new());
        Ok(GraphImporter {
            dir: importer.dir.clone(),
            manifest: importer.manifest.clone(),
            dependencies: self.instances_of(&scope, &scope)?,
        })
    }

    fn new_scope(
        &mut self,
        dependencies: &'g [Edge],
        peers: BTreeMap<String, ResolvedPeer>,
    ) -> Scope<'g> {
        let id = self.next_scope_id;
        self.next_scope_id += 1;
        Scope {
            id,
            dependencies,
            peers,
        }
    }

    /// The scope's dependencies, each pointing at its instance.
    fn instances_of(&mut self, scope: &Scope<'g>, root_scope: &Scope<'g>) -> Result<Vec<Edge>> {
        scope
            .dependencies
            .iter()
            .map(|edge| {
                let target = match &edge.target {
                    EdgeTarget::Package(id) => {
                        let (instance, _) = self.instance(scope, root_scope, &edge.name, id)?;
                        EdgeTarget::Package(instance)
                    }
                    EdgeTarget::Importer(_) => edge.target.clone(),
                };
                Ok(Edge {
                    target,
                    ..edge.clone()
                })
            })
            .collect()
    }

    /// The instance the package `source_id`, known as `name` inside `scope`, resolves to there,
    /// building it (and everything below it) the first time.
    fn instance(
        &mut self,
        scope: &Scope<'g>,
        root_scope: &Scope<'g>,
        name: &str,
        source_id: &NodeId,
    ) -> Result<(NodeId, Rc<PeerChain>)> {
        let Some(node) = self.source.nodes.get(source_id) else {
            let chain = PeerChain::new(source_id, &BTreeMap::new());
            return Ok((source_id.clone(), Rc::new(chain)));
        };

        let key = (scope.id, name.to_string());
        let peers = if self.resolving.insert(key.clone()) {
            let peers = self.resolve_node_peers(scope, root_scope, source_id, node)?;
            self.resolving.remove(&key);
            peers
        } else {
            BTreeMap::new()
        };

        let chain = PeerChain::new(source_id, &peers);
        if self.is_endless(&chain, &peers) {
            return Err(self.endless_nesting(&chain).into());
        }
        let instance_id = self.build(root_scope, source_id, node, peers)?;
        Ok((instance_id, Rc::new(chain)))
    }

    /// Creates the instance of the package `source_id` with `peers`, unless it already exists or is
    /// being created further up the stack (a dependency cycle).
    fn build(
        &mut self,
        root_scope: &Scope<'g>,
        source_id: &NodeId,
        node: &'g ResolvedNode,
        peers: BTreeMap<String, ResolvedPeer>,
    ) -> Result<NodeId> {
        let instance_id = self.instance_id(root_scope, source_id, &peers);
        let is_known = self.instances.contains_key(&instance_id);
        if is_known || !self.in_progress.insert(instance_id.clone()) {
            return Ok(instance_id);
        }
        self.building.push(source_id.clone());

        // An instance other importers reuse can't depend on what happened to be resolving when
        // it was first needed.
        let outer_resolving = self
            .shared
            .is_some()
            .then(|| std::mem::take(&mut self.resolving));
        let child_scope = self.new_scope(&node.dependencies, peers.clone());
        let mut dependencies = self.instances_of(&child_scope, root_scope)?;
        if let Some(outer_resolving) = outer_resolving {
            self.resolving = outer_resolving;
        }
        dependencies.extend(peers.into_iter().map(|(name, peer)| Edge {
            name,
            spec: None,
            target: peer.target,
            kind: DependencyKind::Peer,
        }));
        dependencies.sort_by(|a, b| a.name.cmp(&b.name));

        self.building.pop();
        self.in_progress.remove(&instance_id);
        self.instances.insert(
            instance_id.clone(),
            ResolvedNode {
                artifact: node.artifact.clone(),
                dependencies,
                peers: node.peers.clone(),
            },
        );
        Ok(instance_id)
    }

    /// Whether resolving goes round in a loop: the same package keeps being nested in its own
    /// peers while the same packages keep being built. A long run of different packages that need
    /// one another's peers does the first but not the second, and ends.
    fn is_endless(&self, chain: &PeerChain, peers: &BTreeMap<String, ResolvedPeer>) -> bool {
        let is_short = chain.length <= MAX_REPEATS_IN_LONG_ID;
        if is_short {
            return false;
        }
        let peer_ids = peers.values().filter_map(|peer| peer.target.package());
        let id_length: usize = peer_ids.map(|id| id.as_str().len()).sum();
        let limit = if id_length > LONG_ID {
            MAX_REPEATS_IN_LONG_ID
        } else {
            MAX_REPEATS
        };
        chain.repeats() > limit && most_repeats(&self.building) > limit
    }

    /// Names the packages in the loop: the peers nested between two turns of `chain`'s package,
    /// and the packages being built since one of them last came up.
    fn endless_nesting(&self, chain: &PeerChain) -> PeerError {
        let mut packages = BTreeSet::from([&chain.package]);
        let nested = chain.packages().skip(1);
        packages.extend(nested.take_while(|id| **id != chain.package));
        let mut built = HashSet::new();
        let latest_first = self.building.iter().rev();
        packages.extend(latest_first.take_while(|id| built.insert(*id)));
        PeerError::EndlessNesting {
            packages: packages.into_iter().map(NodeId::to_string).collect(),
        }
    }

    /// Names the instance of `source_id` with `peers` below the importer `root_scope` belongs to.
    fn instance_id(
        &mut self,
        root_scope: &Scope<'g>,
        source_id: &NodeId,
        peers: &BTreeMap<String, ResolvedPeer>,
    ) -> NodeId {
        let own: BTreeMap<&str, NodeId> = peers
            .iter()
            .map(|(name, peer)| (name.as_str(), target_id(name, &peer.target)))
            .collect();
        let Some(shared) = &mut self.shared else {
            return source_id.with_peers(own.values());
        };

        let from_importer = shared
            .importer_peers
            .below(source_id, root_scope.dependencies)
            .into_iter()
            .map(|(name, target)| (name, target_id(name, target)))
            .collect();
        shared
            .ids
            .while_resolving(source_id, &own, &from_importer, shared.importer)
    }

    fn resolve_node_peers(
        &mut self,
        scope: &Scope<'g>,
        root_scope: &Scope<'g>,
        node_id: &NodeId,
        node: &ResolvedNode,
    ) -> Result<BTreeMap<String, ResolvedPeer>> {
        let mut resolved = BTreeMap::new();
        for peer in &node.peers {
            let Some(provided) = self.resolve_peer(scope, root_scope, peer)? else {
                if !peer.optional {
                    self.warnings.insert(format!(
                        "{node_id} needs peer {}@{}, which could not be resolved",
                        peer.name, peer.range
                    ));
                }
                continue;
            };
            if let Some(version) = &provided.version {
                self.check_range(node_id, peer, version);
            }
            resolved.insert(peer.name.clone(), provided);
        }
        Ok(resolved)
    }

    /// The parent's dependency or peer of that name, then the importer's, then the peer's own
    /// resolution (npm ≥ 7 installs missing peers); optional peers are only ever provided.
    fn resolve_peer(
        &mut self,
        scope: &Scope<'g>,
        root_scope: &Scope<'g>,
        peer: &PeerDependency,
    ) -> Result<Option<ResolvedPeer>> {
        if let Some(provided) = scope.peers.get(&peer.name) {
            let is_visible = self.shared.is_some() || self.is_built(&provided.target);
            return Ok(is_visible.then(|| provided.clone()));
        }
        for candidate_scope in [scope, root_scope] {
            let provided = candidate_scope
                .dependencies
                .iter()
                .find(|edge| edge.name == peer.name);
            if let Some(edge) = provided {
                return self.provided_by(candidate_scope, root_scope, edge);
            }
        }

        let Some(candidate) = &peer.candidate else {
            return Ok(None);
        };
        self.package_peer(scope, root_scope, &peer.name, candidate)
    }

    fn provided_by(
        &mut self,
        scope: &Scope<'g>,
        root_scope: &Scope<'g>,
        edge: &'g Edge,
    ) -> Result<Option<ResolvedPeer>> {
        match &edge.target {
            EdgeTarget::Package(id) => self.package_peer(scope, root_scope, &edge.name, id),
            EdgeTarget::Importer(id) => {
                let member = self.source.importers.get(id);
                Ok(member.map(|member| ResolvedPeer {
                    target: edge.target.clone(),
                    version: member.manifest.version.clone(),
                    chain: None,
                }))
            }
        }
    }

    fn package_peer(
        &mut self,
        scope: &Scope<'g>,
        root_scope: &Scope<'g>,
        name: &str,
        source_id: &NodeId,
    ) -> Result<Option<ResolvedPeer>> {
        let Some(node) = self.source.nodes.get(source_id) else {
            return Ok(None);
        };
        let (instance, chain) = self.instance(scope, root_scope, name, source_id)?;
        Ok(Some(ResolvedPeer {
            target: EdgeTarget::Package(instance),
            version: Some(node.artifact.version.clone()),
            chain: Some(chain),
        }))
    }

    /// Whether a peer's instance is finished. Single-project lockfiles leave out a peer that is
    /// a parent's peer still being built (a dependency cycle), and must stay as they are.
    fn is_built(&self, target: &EdgeTarget) -> bool {
        target.package().is_none_or(|id| {
            let has_plain_id = self.source.nodes.contains_key(id);
            has_plain_id || self.instances.contains_key(id)
        })
    }

    fn check_range(&mut self, node_id: &NodeId, peer: &PeerDependency, version: &str) {
        let satisfies = match (Range::parse(&peer.range), Version::parse(version)) {
            (Ok(range), Ok(parsed)) => range.satisfies(&parsed),
            _ => true,
        };
        if !satisfies {
            self.warnings.insert(format!(
                "{node_id} wants peer {}@{} but gets {version}",
                peer.name, peer.range
            ));
        }
    }
}

fn most_repeats(packages: &[NodeId]) -> usize {
    let mut repeats: HashMap<&NodeId, usize> = HashMap::new();
    for package in packages {
        *repeats.entry(package).or_default() += 1;
    }
    repeats.into_values().max().unwrap_or_default()
}

/// How a peer called `name` appears in the id of an instance that has it.
pub(super) fn target_id(name: &str, target: &EdgeTarget) -> NodeId {
    match target {
        EdgeTarget::Package(id) => id.clone(),
        EdgeTarget::Importer(dir) => NodeId::workspace(name, dir),
    }
}

#[cfg(test)]
mod tests {
    use super::super::lock::lock_key;
    use super::*;
    use resolver::{ArtifactSource, ResolvedArtifact};

    struct GraphBuilder {
        graph: ResolutionGraph,
    }

    impl GraphBuilder {
        fn new() -> Self {
            Self {
                graph: ResolutionGraph::default(),
            }
        }

        fn package(
            mut self,
            id: &str,
            dependencies: &[&str],
            peers: &[(&str, &str, Option<&str>)],
        ) -> Self {
            let (name, version) = id.rsplit_once('@').unwrap();
            let node = ResolvedNode {
                artifact: ResolvedArtifact {
                    name: name.to_string(),
                    version: version.to_string(),
                    source: ArtifactSource::Registry {
                        tarball_url: String::new(),
                    },
                    integrity: None,
                    platform: Default::default(),
                    package: None,
                },
                dependencies: dependencies.iter().map(|target| edge(target)).collect(),
                peers: peers
                    .iter()
                    .map(|(name, range, candidate)| PeerDependency {
                        name: name.to_string(),
                        range: range.to_string(),
                        optional: candidate.is_none(),
                        candidate: candidate.map(node_id),
                    })
                    .collect(),
            };
            self.graph.nodes.insert(node_id(id), node);
            self
        }

        fn roots(self, roots: &[&str]) -> ResolutionGraph {
            self.importer(ROOT_IMPORTER, roots).graph
        }

        fn importer(mut self, id: &str, dependencies: &[&str]) -> Self {
            self.graph
                .importers
                .insert(id.to_string(), importer(dependencies));
            self
        }

        /// A workspace package without dependencies.
        fn member(mut self, id: &str, manifest: serde_json::Value) -> Self {
            let member = GraphImporter {
                manifest: serde_json::from_value(manifest).unwrap(),
                ..importer(&[])
            };
            self.graph.importers.insert(id.to_string(), member);
            self
        }
    }

    fn importer(dependencies: &[&str]) -> GraphImporter {
        GraphImporter {
            dir: "/work/app".into(),
            manifest: serde_json::from_str("{}").unwrap(),
            dependencies: dependencies.iter().map(|target| edge(target)).collect(),
        }
    }

    fn node_id(id: &str) -> NodeId {
        let (name, version) = id.rsplit_once('@').unwrap();
        NodeId::new(name, version)
    }

    /// An edge to `<name>@<version>`, to the member in `<name>@workspace:<dir>`, or to the package
    /// `<alias>=<name>@<version>` stands for.
    fn edge(target: &str) -> Edge {
        let (alias, target) = target
            .split_once('=')
            .map_or((None, target), |(alias, target)| (Some(alias), target));
        let (name, version) = target.rsplit_once('@').unwrap();
        Edge {
            name: alias.unwrap_or(name).to_string(),
            spec: None,
            target: match version.strip_prefix("workspace:") {
                Some(dir) => EdgeTarget::Importer(dir.to_string()),
                None => EdgeTarget::Package(node_id(target)),
            },
            kind: DependencyKind::Production,
        }
    }

    fn instance<'a>(resolution: &'a PeerResolution, id: &str) -> &'a ResolvedNode {
        resolution
            .graph
            .nodes
            .iter()
            .find(|(instance_id, _)| instance_id.to_string() == id)
            .map(|(_, node)| node)
            .unwrap_or_else(|| panic!("no instance {id}"))
    }

    fn peer_of(resolution: &PeerResolution, id: &str, peer: &str) -> String {
        instance(resolution, id)
            .dependencies
            .iter()
            .find(|edge| edge.name == peer && edge.kind == DependencyKind::Peer)
            .map(target_id)
            .unwrap_or_else(|| panic!("{id} has no peer {peer}"))
    }

    fn target_id(edge: &Edge) -> String {
        edge.target.package().unwrap().to_string()
    }

    fn root_dependencies(resolution: &PeerResolution) -> &[Edge] {
        &resolution.graph.importers[ROOT_IMPORTER].dependencies
    }

    #[test]
    fn test_peer_resolves_to_the_projects_dependency() {
        let graph = GraphBuilder::new()
            .package("react@19.2.0", &[], &[])
            .package(
                "query@5.0.0",
                &[],
                &[("react", "^18 || ^19", Some("react@19.2.0"))],
            )
            .roots(&["react@19.2.0", "query@5.0.0"]);

        let resolution = resolve_peers(&graph).unwrap();

        assert_eq!(
            target_id(&root_dependencies(&resolution)[1]),
            "query@5.0.0_react@19.2.0"
        );
        assert_eq!(
            peer_of(&resolution, "query@5.0.0_react@19.2.0", "react"),
            "react@19.2.0"
        );
        assert!(resolution.warnings.is_empty(), "{:?}", resolution.warnings);
    }

    #[test]
    fn test_subtrees_with_different_peers_get_separate_instances() {
        let graph = GraphBuilder::new()
            .package("react@18.3.1", &[], &[])
            .package("react@19.2.0", &[], &[])
            .package("lib@1.0.0", &[], &[("react", "*", Some("react@19.2.0"))])
            .package("app-a@1.0.0", &["react@18.3.1", "lib@1.0.0"], &[])
            .package("app-b@1.0.0", &["react@19.2.0", "lib@1.0.0"], &[])
            .roots(&["app-a@1.0.0", "app-b@1.0.0"]);

        let resolution = resolve_peers(&graph).unwrap();

        let instances: Vec<String> = resolution
            .graph
            .nodes
            .keys()
            .map(NodeId::to_string)
            .filter(|id| id.starts_with("lib@"))
            .collect();
        assert_eq!(
            instances,
            ["lib@1.0.0_react@18.3.1", "lib@1.0.0_react@19.2.0"]
        );
        let app_a = instance(&resolution, "app-a@1.0.0");
        let lib_of_a = app_a
            .dependencies
            .iter()
            .find(|edge| edge.name == "lib")
            .unwrap();
        assert_eq!(target_id(lib_of_a), "lib@1.0.0_react@18.3.1");
    }

    #[test]
    fn test_missing_peer_is_installed_and_optional_peer_skipped() {
        let graph = GraphBuilder::new()
            .package("react@19.2.0", &[], &[])
            .package(
                "query@5.0.0",
                &[],
                &[
                    ("react", "^19", Some("react@19.2.0")),
                    ("react-native", "*", None),
                ],
            )
            .roots(&["query@5.0.0"]);

        let resolution = resolve_peers(&graph).unwrap();

        let instance = "query@5.0.0_react@19.2.0";
        assert_eq!(peer_of(&resolution, instance, "react"), "react@19.2.0");
        assert!(
            resolution
                .graph
                .nodes
                .contains_key(&node_id("react@19.2.0"))
        );
        assert!(resolution.warnings.is_empty(), "{:?}", resolution.warnings);
    }

    #[test]
    fn test_each_importer_provides_peers_to_its_own_dependencies() {
        let graph = GraphBuilder::new()
            .package("react@18.3.1", &[], &[])
            .package("react@19.2.0", &[], &[])
            .package("query@5.0.0", &[], &[("react", "*", Some("react@19.2.0"))])
            .importer("apps/admin", &["react@19.2.0", "query@5.0.0"])
            .importer("apps/web", &["react@18.3.1", "query@5.0.0"])
            .graph;

        let resolution = resolve_peers(&graph).unwrap();

        let query_of = |id: &str| target_id(&resolution.graph.importers[id].dependencies[1]);
        assert_eq!(query_of("apps/admin"), "query@5.0.0_react@19.2.0");
        assert_eq!(query_of("apps/web"), "query@5.0.0_react@18.3.1");
    }

    /// The id reached from an importer by following dependency names.
    fn follow(resolution: &PeerResolution, importer: &str, path: &[&str]) -> String {
        let mut edges = &resolution.graph.importers[importer].dependencies;
        let mut reached = String::new();
        for name in path {
            let edge = edges
                .iter()
                .find(|edge| edge.name == *name)
                .unwrap_or_else(|| panic!("{importer} has no {name} along {path:?}"));
            reached = target_id(edge);
            edges = &instance(resolution, &reached).dependencies;
        }
        reached
    }

    #[test]
    fn test_importers_with_different_peers_get_different_instances() {
        let graph = GraphBuilder::new()
            .package("react@18.3.1", &[], &[])
            .package("react@19.2.0", &[], &[])
            .package("a@1.0.0", &["b@1.0.0"], &[])
            .package("b@1.0.0", &[], &[("react", "*", Some("react@19.2.0"))])
            .importer("apps/admin", &["a@1.0.0", "react@19.2.0"])
            .importer("apps/web", &["a@1.0.0", "react@18.3.1"])
            .graph;

        let resolution = resolve_peers(&graph).unwrap();

        let follow = |importer, path: &[&str]| follow(&resolution, importer, path);
        assert_eq!(follow("apps/web", &["a"]), "a@1.0.0_react@18.3.1");
        assert_eq!(follow("apps/admin", &["a"]), "a@1.0.0_react@19.2.0");
        assert_eq!(follow("apps/web", &["a", "b", "react"]), "react@18.3.1");
        assert_eq!(follow("apps/admin", &["a", "b", "react"]), "react@19.2.0");
    }

    #[test]
    fn test_importers_with_the_same_peers_share_an_instance() {
        let graph = GraphBuilder::new()
            .package("react@19.2.0", &[], &[])
            .package("a@1.0.0", &["b@1.0.0"], &[])
            .package("b@1.0.0", &[], &[("react", "*", Some("react@19.2.0"))])
            .importer("apps/admin", &["a@1.0.0", "react@19.2.0"])
            .importer("apps/web", &["a@1.0.0", "react@19.2.0"])
            .graph;

        let resolution = resolve_peers(&graph).unwrap();

        assert_eq!(
            node_ids(&resolution),
            [
                "a@1.0.0_react@19.2.0",
                "b@1.0.0_react@19.2.0",
                "react@19.2.0"
            ]
        );
    }

    #[test]
    fn test_an_importer_peers_own_peers_count() {
        let graph = GraphBuilder::new()
            .package("react@18.3.1", &[], &[])
            .package("react@19.2.0", &[], &[])
            .package("react-dom@19.2.0", &[], &[("react", "*", None)])
            .package("a@1.0.0", &["b@1.0.0"], &[])
            .package("b@1.0.0", &[], &[("react-dom", "*", None)])
            .importer(
                "apps/admin",
                &["a@1.0.0", "react@19.2.0", "react-dom@19.2.0"],
            )
            .importer("apps/web", &["a@1.0.0", "react@18.3.1", "react-dom@19.2.0"])
            .graph;

        let resolution = resolve_peers(&graph).unwrap();

        let react_of = |importer| follow(&resolution, importer, &["a", "b", "react-dom", "react"]);
        assert_ne!(
            follow(&resolution, "apps/web", &["a"]),
            follow(&resolution, "apps/admin", &["a"])
        );
        assert_eq!(react_of("apps/web"), "react@18.3.1");
        assert_eq!(react_of("apps/admin"), "react@19.2.0");
    }

    #[test]
    fn test_a_single_importer_adds_no_suffix() {
        let graph = GraphBuilder::new()
            .package("react@19.2.0", &[], &[])
            .package("a@1.0.0", &["b@1.0.0"], &[])
            .package("b@1.0.0", &[], &[("react", "*", Some("react@19.2.0"))])
            .roots(&["a@1.0.0", "react@19.2.0"]);

        let resolution = resolve_peers(&graph).unwrap();

        assert_eq!(follow(&resolution, ROOT_IMPORTER, &["a"]), "a@1.0.0");
    }

    #[test]
    fn test_a_member_can_provide_a_peer() {
        let graph = GraphBuilder::new()
            .package("plugin@1.0.0", &[], &[("@acme/ui", "^2", None)])
            .importer(
                "apps/web",
                &["plugin@1.0.0", "@acme/ui@workspace:packages/ui"],
            )
            .member("packages/ui", serde_json::json!({ "version": "1.4.0" }))
            .graph;

        let resolution = resolve_peers(&graph).unwrap();

        let id = "plugin@1.0.0_@acme/ui@workspace:packages/ui";
        assert_eq!(follow(&resolution, "apps/web", &["plugin"]), id);
        assert_eq!(
            instance(&resolution, id).dependencies[0].target,
            EdgeTarget::Importer("packages/ui".to_string())
        );
        assert_eq!(
            resolution.warnings,
            ["plugin@1.0.0 wants peer @acme/ui@^2 but gets 1.4.0"]
        );
    }

    #[test]
    fn test_a_member_without_a_version_satisfies_any_peer_range() {
        let graph = GraphBuilder::new()
            .package("plugin@1.0.0", &[], &[("@acme/ui", "^2", None)])
            .importer(
                "apps/web",
                &["plugin@1.0.0", "@acme/ui@workspace:packages/ui"],
            )
            .member("packages/ui", serde_json::json!({}))
            .graph;

        let resolution = resolve_peers(&graph).unwrap();

        assert!(resolution.warnings.is_empty(), "{:?}", resolution.warnings);
    }

    #[test]
    fn test_peer_cycles_across_importers_terminate() {
        let react_peer = [("react", "*", Some("react@19.2.0"))];
        let graph = GraphBuilder::new()
            .package("react@18.3.1", &[], &[])
            .package("react@19.2.0", &[], &[])
            .package("a@1.0.0", &["b@1.0.0"], &react_peer)
            .package("b@1.0.0", &["a@1.0.0"], &react_peer)
            .importer("apps/admin", &["a@1.0.0", "react@19.2.0"])
            .importer("apps/web", &["a@1.0.0", "react@18.3.1"])
            .graph;

        let resolution = resolve_peers(&graph).unwrap();

        let react_of = |importer| follow(&resolution, importer, &["a", "b", "a", "react"]);
        assert_eq!(react_of("apps/web"), "react@18.3.1");
        assert_eq!(react_of("apps/admin"), "react@19.2.0");
    }

    #[test]
    fn test_a_peer_from_the_parent_does_not_hide_the_importers() {
        // `ui` gets react from `kit`, but `b` is too deep to see that one and asks the importer.
        let graph = GraphBuilder::new()
            .package("react@17.0.2", &[], &[])
            .package("react@18.3.1", &[], &[])
            .package("react@19.2.0", &[], &[])
            .package("kit@1.0.0", &["react@17.0.2", "ui@1.0.0"], &[])
            .package("ui@1.0.0", &["a@1.0.0"], &[("react", "*", None)])
            .package("a@1.0.0", &["b@1.0.0"], &[])
            .package("b@1.0.0", &[], &[("react", "*", None)])
            .importer("apps/admin", &["kit@1.0.0", "react@19.2.0"])
            .importer("apps/web", &["kit@1.0.0", "react@18.3.1"])
            .graph;

        let resolution = resolve_peers(&graph).unwrap();

        let react_of = |importer| follow(&resolution, importer, &["kit", "ui", "a", "b", "react"]);
        assert_eq!(react_of("apps/web"), "react@18.3.1");
        assert_eq!(react_of("apps/admin"), "react@19.2.0");
    }

    #[test]
    fn test_peers_lost_to_a_peer_cycle_count() {
        // `x`'s peer `y` gets an `x` cut short without its own peers, whose `z` asks the importer.
        let graph = GraphBuilder::new()
            .package("y@1.0.0", &[], &[("x", "*", None)])
            .package("y@2.0.0", &[], &[])
            .package("y@3.0.0", &[], &[])
            .package("x@1.0.0", &["z@1.0.0"], &[("y", "*", None)])
            .package("z@1.0.0", &[], &[("y", "*", None)])
            .package("kit@1.0.0", &["x@1.0.0", "y@1.0.0"], &[])
            .importer("apps/admin", &["kit@1.0.0", "y@3.0.0"])
            .importer("apps/web", &["kit@1.0.0", "y@2.0.0"])
            .graph;

        let resolution = resolve_peers(&graph).unwrap();

        let y_of = |importer| follow(&resolution, importer, &["kit", "x", "y", "x", "z", "y"]);
        assert_eq!(y_of("apps/web"), "y@2.0.0");
        assert_eq!(y_of("apps/admin"), "y@3.0.0");
    }

    #[test]
    fn test_peers_of_a_peer_nobody_provides_count() {
        // `one` and `two` are installed on their own, and only `two` asks for react.
        let graph = GraphBuilder::new()
            .package("react@18.3.1", &[], &[])
            .package("react@19.2.0", &[], &[])
            .package("a@1.0.0", &["b@1.0.0"], &[])
            .package("b@1.0.0", &[], &[("one", "*", Some("one@1.0.0"))])
            .package("one@1.0.0", &[], &[("two", "*", Some("two@1.0.0"))])
            .package("two@1.0.0", &[], &[("react", "*", None)])
            .importer("apps/admin", &["a@1.0.0", "react@19.2.0"])
            .importer("apps/web", &["a@1.0.0", "react@18.3.1"])
            .graph;

        let resolution = resolve_peers(&graph).unwrap();

        let react_of = |importer| follow(&resolution, importer, &["a", "b", "one", "two", "react"]);
        assert_eq!(react_of("apps/web"), "react@18.3.1");
        assert_eq!(react_of("apps/admin"), "react@19.2.0");
    }

    #[test]
    fn test_ids_that_read_the_same_are_told_apart() {
        // Both importers give `lib` an `@preact/compat@10.0.0`, but under different names.
        let graph = GraphBuilder::new()
            .package("@preact/compat@10.0.0", &[], &[])
            .package(
                "lib@1.0.0",
                &[],
                &[("@preact/compat", "*", None), ("react", "*", None)],
            )
            .importer("apps/admin", &["lib@1.0.0", "@preact/compat@10.0.0"])
            .importer("apps/web", &["lib@1.0.0", "react=@preact/compat@10.0.0"])
            .graph;

        let resolution = resolve_peers(&graph).unwrap();

        let admin = follow(&resolution, "apps/admin", &["lib"]);
        let web = follow(&resolution, "apps/web", &["lib"]);
        assert_ne!(admin, web);
        let readable = "lib@1.0.0_@preact/compat@10.0.0_";
        assert!(admin.starts_with(readable), "{admin}");
        assert!(web.starts_with(readable), "{web}");
        assert_eq!(
            follow(&resolution, "apps/web", &["lib", "react"]),
            "@preact/compat@10.0.0"
        );
    }

    #[test]
    fn test_telling_ids_apart_does_not_depend_on_where_the_workspace_is() {
        let locked_ids = |root: &str| -> Vec<String> {
            let compat = format!("compat@file:{root}/libs/compat");
            let lib = format!("lib@file:{root}/libs/lib");
            let mut graph = GraphBuilder::new()
                .package(&compat, &[], &[])
                .package(&lib, &[], &[("compat", "*", None), ("react", "*", None)])
                .importer(ROOT_IMPORTER, &[&lib, &compat])
                .importer("apps/web", &[&lib, &format!("react={compat}")])
                .graph;
            graph.importers.get_mut(ROOT_IMPORTER).unwrap().dir = root.into();
            let resolution = resolve_peers(&graph).unwrap();
            let ids = resolution.graph.nodes.keys();
            ids.map(|id| lock_key(id, Path::new(root))).collect()
        };

        let ids = locked_ids("/home/one/repo");

        let hashed = ids.iter().filter(|id| id.contains("_instance@"));
        assert_eq!(hashed.count(), 2, "{ids:?}");
        assert_eq!(ids, locked_ids("/srv/two"));
    }

    #[test]
    fn test_a_peer_still_being_built_is_not_lost() {
        // `bundler` depends, through `plugin`, on packages that have it as a peer.
        let bundler_peer = [("bundler", "*", None)];
        let packages = || {
            GraphBuilder::new()
                .package("cli@1.0.0", &[], &[])
                .package("bundler@5.0.0", &["plugin@1.0.0"], &[("cli", "*", None)])
                .package("plugin@1.0.0", &["helper@1.0.0"], &bundler_peer)
                .package("helper@1.0.0", &[], &bundler_peer)
        };
        let graph = packages()
            .importer("apps/admin", &["bundler@5.0.0", "cli@1.0.0"])
            .importer("apps/web", &["bundler@5.0.0", "cli@1.0.0"])
            .graph;

        let resolution = resolve_peers(&graph).unwrap();

        assert_eq!(
            follow(
                &resolution,
                "apps/web",
                &["bundler", "plugin", "helper", "bundler"]
            ),
            follow(&resolution, "apps/web", &["bundler"])
        );
        assert!(resolution.warnings.is_empty(), "{:?}", resolution.warnings);
    }

    /// Follows both graphs from one importer in step, checking they lead to the same packages.
    fn assert_same_tree(importer: &str, left: &PeerResolution, right: &PeerResolution) {
        if let Some(difference) = tree_difference(importer, left, right) {
            panic!("{difference}");
        }
    }

    /// Where the trees of one importer first lead to different packages.
    fn tree_difference(
        importer: &str,
        left: &PeerResolution,
        right: &PeerResolution,
    ) -> Option<String> {
        let sorted = |edges: &[Edge]| {
            let mut edges = edges.to_vec();
            edges.sort_by(|a, b| a.name.cmp(&b.name));
            edges
        };
        let direct = |resolution: &PeerResolution| {
            sorted(&resolution.graph.importers[importer].dependencies)
        };
        let below = |resolution: &PeerResolution, id: &NodeId| {
            sorted(&resolution.graph.nodes[id].dependencies)
        };
        let release = |resolution: &PeerResolution, id: &NodeId| {
            let artifact = &resolution.graph.nodes[id].artifact;
            (artifact.name.clone(), artifact.version.clone())
        };
        let names = |edges: &[Edge]| -> Vec<String> {
            edges.iter().map(|edge| edge.name.clone()).collect()
        };

        let mut pending = vec![(importer.to_string(), direct(left), direct(right))];
        let mut seen = HashSet::new();
        while let Some((path, left_edges, right_edges)) = pending.pop() {
            let (left_names, right_names) = (names(&left_edges), names(&right_edges));
            if left_names != right_names {
                return Some(format!("below {path}: {left_names:?} or {right_names:?}"));
            }
            for (left_edge, right_edge) in left_edges.iter().zip(&right_edges) {
                let path = format!("{path} > {}", left_edge.name);
                let packages = left_edge.target.package().zip(right_edge.target.package());
                let Some((left_id, right_id)) = packages else {
                    if left_edge.target != right_edge.target {
                        return Some(path);
                    }
                    continue;
                };
                if release(left, left_id) != release(right, right_id) {
                    return Some(format!("{path}: {left_id} or {right_id}"));
                }
                if seen.insert((left_id.clone(), right_id.clone())) {
                    pending.push((path, below(left, left_id), below(right, right_id)));
                }
            }
        }
        None
    }

    /// A small random graph: packages `p0`…`p5` in two versions, depending on packages and
    /// declaring peers, some without a candidate, installed for three importers.
    fn random_graph(seed: u64) -> ResolutionGraph {
        let mut below = random_numbers(seed);
        const NAMES: usize = 6;
        let mut builder = GraphBuilder::new();
        for name in 0..NAMES {
            for version in 1..=2 {
                let mut dependencies = Vec::new();
                let mut peers = Vec::new();
                for other in (0..NAMES).filter(|other| *other != name) {
                    let target = format!("p{other}@{}.0.0", 1 + below(2));
                    // Dependencies only lead to higher names, which makes endless loops rare but
                    // not impossible: an auto-installed peer can still close one. None of the
                    // seeds used here does.
                    let can_depend = other > name;
                    match below(10) {
                        0..=2 if can_depend => dependencies.push(target),
                        3 => peers.push((format!("p{other}"), Some(target))),
                        4 => peers.push((format!("p{other}"), None)),
                        _ => {}
                    }
                }
                let dependencies: Vec<&str> = dependencies.iter().map(String::as_str).collect();
                let peers: Vec<(&str, &str, Option<&str>)> = peers
                    .iter()
                    .map(|(name, candidate)| (name.as_str(), "*", candidate.as_deref()))
                    .collect();
                builder = builder.package(&format!("p{name}@{version}.0.0"), &dependencies, &peers);
            }
        }
        for importer in ["a", "b", "c"] {
            let mut dependencies = Vec::new();
            for name in 0..NAMES {
                match below(4) {
                    0 => dependencies.push(format!("p{name}@1.0.0")),
                    1 => dependencies.push(format!("p{name}@2.0.0")),
                    2 if name == 0 => dependencies.push("p0@workspace:c".to_string()),
                    _ => {}
                }
            }
            let dependencies: Vec<&str> = dependencies.iter().map(String::as_str).collect();
            builder = builder.importer(importer, &dependencies);
        }
        builder.graph
    }

    /// Numbers below the limit each call names, always the same ones for a seed.
    fn random_numbers(seed: u64) -> impl FnMut(usize) -> usize {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        move |limit| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 33) as usize % limit
        }
    }

    /// `graph` as a later install sees it, where peers may resolve to other fallbacks: whichever
    /// version is locked, or none.
    fn with_other_fallbacks(graph: &ResolutionGraph, seed: u64) -> ResolutionGraph {
        let mut below = random_numbers(seed);
        let mut later = graph.clone();
        let peers = later.nodes.values_mut().flat_map(|node| &mut node.peers);
        for peer in peers.filter(|peer| !peer.optional) {
            peer.candidate = match below(4) {
                0 => None,
                1 => Some(NodeId::new(&peer.name, "1.0.0")),
                2 => Some(NodeId::new(&peer.name, "2.0.0")),
                _ => continue,
            };
        }
        later
    }

    #[test]
    fn test_ids_depend_only_on_what_was_resolved() {
        let mut same_trees = 0;
        for seed in 1..=500 {
            let graph = random_graph(seed);
            let fresh = resolve_peers(&graph).unwrap();
            let locked = resolve_peers(&with_other_fallbacks(&graph, seed + 1)).unwrap();
            let is_same_tree = graph
                .importers
                .keys()
                .all(|id| tree_difference(id, &fresh, &locked).is_none());
            if is_same_tree {
                same_trees += 1;
                assert_eq!(node_ids(&fresh), node_ids(&locked), "seed {seed}");
            }
        }
        assert!(same_trees > 100, "only {same_trees} graphs kept their tree");
    }

    #[test]
    fn test_a_fallback_nobody_needs_leaves_ids_alone() {
        // `polyfill` depends on `helper`, whose peer `core` the importer provides. The newest
        // `core` needs a `parser` that the locked one doesn't.
        let ids_with_fallback = |core: &str| {
            let core_peer = [("core", "*", Some(core))];
            let graph = GraphBuilder::new()
                .package("parser@1.0.0", &[], &[])
                .package("core@1.0.0", &[], &[])
                .package("core@2.0.0", &["traverse@1.0.0"], &[])
                .package("traverse@1.0.0", &[], &[("parser", "*", None)])
                .package("helper@1.0.0", &[], &core_peer)
                .package("polyfill@1.0.0", &["helper@1.0.0"], &core_peer)
                .importer(
                    "packages/a",
                    &["core@1.0.0", "parser@1.0.0", "polyfill@1.0.0"],
                )
                .member("packages/b", serde_json::json!({}))
                .graph;
            node_ids(&resolve_peers(&graph).unwrap())
        };

        let fresh = ids_with_fallback("core@2.0.0");

        assert_eq!(fresh, ids_with_fallback("core@1.0.0"));
        assert_eq!(
            fresh,
            [
                "core@1.0.0",
                "helper@1.0.0_core@1.0.0",
                "parser@1.0.0",
                "polyfill@1.0.0_core@1.0.0"
            ]
        );
    }

    #[test]
    fn test_sharing_instances_never_changes_what_an_importer_gets() {
        for seed in 1..=500 {
            let graph = random_graph(seed);
            let shared = resolve_peers(&graph).unwrap();
            for id in graph.importers.keys() {
                let mut alone = graph.clone();
                for (other, importer) in &mut alone.importers {
                    if other != id {
                        importer.dependencies.clear();
                    }
                }
                assert_same_tree(id, &shared, &resolve_peers(&alone).unwrap());
            }
        }
    }

    #[test]
    fn test_the_order_of_dependencies_does_not_change_the_result() {
        for seed in 1..=500 {
            let graph = random_graph(seed);
            let mut reversed = graph.clone();
            for importer in reversed.importers.values_mut() {
                importer.dependencies.reverse();
            }
            for node in reversed.nodes.values_mut() {
                node.dependencies.reverse();
            }

            let (forward, backward) = (
                resolve_peers(&graph).unwrap(),
                resolve_peers(&reversed).unwrap(),
            );

            assert_eq!(node_ids(&forward), node_ids(&backward), "seed {seed}");
            assert_eq!(forward.warnings, backward.warnings, "seed {seed}");
            for id in graph.importers.keys() {
                assert_same_tree(id, &forward, &backward);
            }
        }
    }

    fn node_ids(resolution: &PeerResolution) -> Vec<String> {
        resolution
            .graph
            .nodes
            .keys()
            .map(NodeId::to_string)
            .collect()
    }

    #[test]
    fn test_unmet_peer_range_warns() {
        let graph = GraphBuilder::new()
            .package("react@17.0.2", &[], &[])
            .package("query@5.0.0", &[], &[("react", "^18 || ^19", None)])
            .roots(&["react@17.0.2", "query@5.0.0"]);

        let resolution = resolve_peers(&graph).unwrap();

        assert_eq!(
            resolution.warnings,
            ["query@5.0.0 wants peer react@^18 || ^19 but gets 17.0.2"]
        );
    }

    #[test]
    fn test_siblings_that_are_each_others_peers_terminate() {
        let graph = GraphBuilder::new()
            .package("a@1.0.0", &[], &[("b", "*", Some("b@1.0.0"))])
            .package("b@1.0.0", &[], &[("a", "*", Some("a@1.0.0"))])
            .roots(&["a@1.0.0", "b@1.0.0"]);

        let resolution = resolve_peers(&graph).unwrap();

        assert_eq!(root_dependencies(&resolution).len(), 2);
        let has_dangling_target = resolution
            .graph
            .nodes
            .values()
            .flat_map(|node| &node.dependencies)
            .filter_map(|edge| edge.target.package())
            .any(|id| !resolution.graph.nodes.contains_key(id));
        assert!(!has_dangling_target);
    }

    /// `x` and `y` depend on each other, and each one gives the other the peer whose own peer
    /// comes from the other: every turn nests `p` and `q` once more.
    fn endless_loop() -> GraphBuilder {
        GraphBuilder::new()
            .package("x@1.0.0", &["q@1.0.0", "y@1.0.0"], &[("p", "*", None)])
            .package("y@1.0.0", &["p@1.0.0", "x@1.0.0"], &[("q", "*", None)])
            .package("p@1.0.0", &[], &[("q", "*", None)])
            .package("q@1.0.0", &[], &[("p", "*", None)])
    }

    #[test]
    fn test_endless_peer_nesting_is_an_error_naming_the_loop() {
        let single = endless_loop()
            .package("app@1.0.0", &["x@1.0.0"], &[])
            .roots(&["app@1.0.0"]);
        let workspace = endless_loop()
            .importer("apps/admin", &["y@1.0.0"])
            .importer("apps/web", &["x@1.0.0"])
            .graph;

        for graph in [single, workspace] {
            let error = resolve_peers(&graph).err().unwrap();
            assert_eq!(
                error.to_string(),
                "these packages need each other as dependencies and as peers in a loop that never \
                 ends: p@1.0.0, q@1.0.0, x@1.0.0, y@1.0.0"
            );
        }
    }

    /// `length` packages, each depending on the next, that take turns providing `p` and `q`: the
    /// endless loop unrolled, so it nests deeply but ends.
    fn unrolled_loop(length: usize) -> GraphBuilder {
        let mut builder = GraphBuilder::new()
            .package("p@1.0.0", &[], &[("q", "*", None)])
            .package("q@1.0.0", &[], &[("p", "*", None)]);
        for index in 0..length {
            let (provided, needed) = if index % 2 == 0 {
                ("q@1.0.0", "p")
            } else {
                ("p@1.0.0", "q")
            };
            let next = format!("k{}@1.0.0", index + 1);
            let mut dependencies = vec![provided];
            if index + 1 < length {
                dependencies.push(&next);
            }
            let id = format!("k{index}@1.0.0");
            builder = builder.package(&id, &dependencies, &[(needed, "*", None)]);
        }
        builder
    }

    #[test]
    fn test_deep_nesting_that_ends_still_resolves() {
        let length = 6 * MAX_REPEATS;
        let graph = unrolled_loop(length).roots(&["k0@1.0.0"]);

        let resolution = resolve_peers(&graph).unwrap();

        let last = format!("k{}@1.0.0_", length - 1);
        let last_id = node_ids(&resolution)
            .into_iter()
            .find(|id| id.starts_with(&last))
            .unwrap();
        assert!(last_id.matches("p@1.0.0").count() > MAX_REPEATS);
    }

    #[test]
    fn test_long_dependency_chains_resolve() {
        const LENGTH: usize = 3000;
        let mut builder = GraphBuilder::new();
        for index in 0..LENGTH {
            let next = format!("k{}@1.0.0", index + 1);
            let has_next = index + 1 < LENGTH;
            let dependencies: &[&str] = if has_next { &[&next] } else { &[] };
            builder = builder.package(&format!("k{index}@1.0.0"), dependencies, &[]);
        }

        let resolution = resolve_peers(&builder.roots(&["k0@1.0.0"])).unwrap();

        assert_eq!(resolution.graph.nodes.len(), LENGTH);
    }
}
