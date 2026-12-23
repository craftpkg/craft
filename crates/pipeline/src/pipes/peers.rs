use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use lockfile::ROOT_IMPORTER;
use node_semver::{Range, Version};
use resolver::{
    DependencyKind, Edge, EdgeTarget, GraphImporter, NodeId, PeerDependency, ResolutionGraph,
    ResolvedNode,
};

use super::importer_peers::ImporterPeers;
use super::instance_ids::InstanceIds;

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
/// covers all three, so two importers share an instance only when nothing below it can differ.
/// With a lone importer the last part is the same everywhere, and ids leave it out.
pub(crate) fn resolve_peers(graph: &ResolutionGraph) -> PeerResolution {
    let has_several_importers = graph.importers.len() > 1;
    let mut resolver = PeerResolver {
        source: graph,
        shared: has_several_importers.then(|| SharedInstances {
            importer_peers: ImporterPeers::new(graph),
            ids: InstanceIds::default(),
        }),
        instances: BTreeMap::new(),
        in_progress: HashSet::new(),
        resolving: HashSet::new(),
        warnings: BTreeSet::new(),
        next_scope_id: 0,
    };
    let importers = graph
        .importers
        .iter()
        .map(|(id, importer)| (id.clone(), resolver.importer(importer)))
        .collect();

    let resolved = ResolutionGraph {
        importers,
        nodes: resolver.instances,
    };
    let root = graph
        .importers
        .get(ROOT_IMPORTER)
        .map_or(Path::new(""), |importer| &importer.dir);
    PeerResolution {
        graph: match resolver.shared {
            Some(shared) => shared.ids.make_readable(resolved, root),
            None => resolved,
        },
        warnings: resolver.warnings.into_iter().collect(),
    }
}

struct PeerResolver<'g> {
    source: &'g ResolutionGraph,
    /// Only with several importers. A single project keeps the ids it always had, since they are
    /// written to its lockfile.
    shared: Option<SharedInstances<'g>>,
    instances: BTreeMap<NodeId, ResolvedNode>,
    in_progress: HashSet<NodeId>,
    /// `(scope, name)` pairs whose instance is being worked out, to stop siblings that are each
    /// other's peers from recursing forever.
    resolving: HashSet<(usize, String)>,
    warnings: BTreeSet<String>,
    next_scope_id: usize,
}

/// What naming instances takes when several importers share them.
struct SharedInstances<'g> {
    importer_peers: ImporterPeers<'g>,
    ids: InstanceIds,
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
}

impl<'g> PeerResolver<'g> {
    /// The importer with each dependency pointing at its instance, its own dependencies being
    /// where packages below it find peers their parents don't provide.
    fn importer(&mut self, importer: &'g GraphImporter) -> GraphImporter {
        let scope = self.new_scope(&importer.dependencies, BTreeMap::new());
        GraphImporter {
            dir: importer.dir.clone(),
            manifest: importer.manifest.clone(),
            dependencies: self.instances_of(&scope, &scope),
        }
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
    fn instances_of(&mut self, scope: &Scope<'g>, root_scope: &Scope<'g>) -> Vec<Edge> {
        scope
            .dependencies
            .iter()
            .map(|edge| {
                let target = match &edge.target {
                    EdgeTarget::Package(id) => {
                        EdgeTarget::Package(self.instance(scope, root_scope, &edge.name, id))
                    }
                    EdgeTarget::Importer(_) => edge.target.clone(),
                };
                Edge {
                    target,
                    ..edge.clone()
                }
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
    ) -> NodeId {
        let Some(node) = self.source.nodes.get(source_id) else {
            return source_id.clone();
        };

        let key = (scope.id, name.to_string());
        let peers = if self.resolving.insert(key.clone()) {
            let peers = self.resolve_node_peers(scope, root_scope, source_id, node);
            self.resolving.remove(&key);
            peers
        } else {
            BTreeMap::new()
        };
        self.build(root_scope, source_id, node, peers)
    }

    /// Creates the instance of the package `source_id` with `peers`, unless it already exists or is
    /// being created further up the stack (a dependency cycle).
    fn build(
        &mut self,
        root_scope: &Scope<'g>,
        source_id: &NodeId,
        node: &'g ResolvedNode,
        peers: BTreeMap<String, ResolvedPeer>,
    ) -> NodeId {
        let instance_id = self.instance_id(root_scope, source_id, &peers);
        let is_known = self.instances.contains_key(&instance_id);
        if is_known || !self.in_progress.insert(instance_id.clone()) {
            return instance_id;
        }

        // An instance other importers reuse can't depend on what happened to be resolving when
        // it was first needed.
        let outer_resolving = self
            .shared
            .is_some()
            .then(|| std::mem::take(&mut self.resolving));
        let child_scope = self.new_scope(&node.dependencies, peers.clone());
        let mut dependencies = self.instances_of(&child_scope, root_scope);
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

        self.in_progress.remove(&instance_id);
        self.instances.insert(
            instance_id.clone(),
            ResolvedNode {
                artifact: node.artifact.clone(),
                dependencies,
                peers: node.peers.clone(),
            },
        );
        instance_id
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
        shared.ids.exact(source_id, &own, &from_importer)
    }

    fn resolve_node_peers(
        &mut self,
        scope: &Scope<'g>,
        root_scope: &Scope<'g>,
        node_id: &NodeId,
        node: &ResolvedNode,
    ) -> BTreeMap<String, ResolvedPeer> {
        let mut resolved = BTreeMap::new();
        for peer in &node.peers {
            let Some(provided) = self.resolve_peer(scope, root_scope, peer) else {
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
        resolved
    }

    /// The parent's dependency or peer of that name, then the importer's, then the peer's own
    /// resolution (npm ≥ 7 installs missing peers); optional peers are only ever provided.
    fn resolve_peer(
        &mut self,
        scope: &Scope<'g>,
        root_scope: &Scope<'g>,
        peer: &PeerDependency,
    ) -> Option<ResolvedPeer> {
        if let Some(provided) = scope.peers.get(&peer.name) {
            let is_visible = self.shared.is_some() || self.is_built(&provided.target);
            return is_visible.then(|| provided.clone());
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

        let candidate = peer.candidate.as_ref()?;
        self.package_peer(scope, root_scope, &peer.name, candidate)
    }

    fn provided_by(
        &mut self,
        scope: &Scope<'g>,
        root_scope: &Scope<'g>,
        edge: &'g Edge,
    ) -> Option<ResolvedPeer> {
        match &edge.target {
            EdgeTarget::Package(id) => self.package_peer(scope, root_scope, &edge.name, id),
            EdgeTarget::Importer(id) => Some(ResolvedPeer {
                target: edge.target.clone(),
                version: self.source.importers.get(id)?.manifest.version.clone(),
            }),
        }
    }

    fn package_peer(
        &mut self,
        scope: &Scope<'g>,
        root_scope: &Scope<'g>,
        name: &str,
        source_id: &NodeId,
    ) -> Option<ResolvedPeer> {
        let version = self.source.nodes.get(source_id)?.artifact.version.clone();
        let instance = self.instance(scope, root_scope, name, source_id);
        Some(ResolvedPeer {
            target: EdgeTarget::Package(instance),
            version: Some(version),
        })
    }

    /// Whether a peer's instance is finished. Single-project lockfiles leave out a peer that is
    /// a parent's peer still being built (a dependency cycle), and must stay as they are.
    fn is_built(&self, target: &EdgeTarget) -> bool {
        target
            .package()
            .is_none_or(|id| self.source.nodes.contains_key(id) || self.instances.contains_key(id))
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

/// How a peer called `name` appears in the id of an instance that has it.
fn target_id(name: &str, target: &EdgeTarget) -> NodeId {
    match target {
        EdgeTarget::Package(id) => id.clone(),
        EdgeTarget::Importer(dir) => NodeId::workspace(name, dir),
    }
}

#[cfg(test)]
mod tests {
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

        let resolution = resolve_peers(&graph);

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

        let resolution = resolve_peers(&graph);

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

        let resolution = resolve_peers(&graph);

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

        let resolution = resolve_peers(&graph);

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

        let resolution = resolve_peers(&graph);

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

        let resolution = resolve_peers(&graph);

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

        let resolution = resolve_peers(&graph);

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

        let resolution = resolve_peers(&graph);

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

        let resolution = resolve_peers(&graph);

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

        let resolution = resolve_peers(&graph);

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

        let resolution = resolve_peers(&graph);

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

        let resolution = resolve_peers(&graph);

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

        let resolution = resolve_peers(&graph);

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

        let resolution = resolve_peers(&graph);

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

        let resolution = resolve_peers(&graph);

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

        let resolution = resolve_peers(&graph);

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
        let edges_of = |resolution: &PeerResolution, id: &NodeId| {
            let mut edges = resolution.graph.nodes[id].dependencies.clone();
            edges.sort_by(|a, b| a.name.cmp(&b.name));
            edges
        };
        let mut left_edges = left.graph.importers[importer].dependencies.clone();
        let mut right_edges = right.graph.importers[importer].dependencies.clone();
        left_edges.sort_by(|a, b| a.name.cmp(&b.name));
        right_edges.sort_by(|a, b| a.name.cmp(&b.name));
        let mut pending = vec![(importer.to_string(), left_edges, right_edges)];
        let mut seen = HashSet::new();
        while let Some((path, left_edges, right_edges)) = pending.pop() {
            let names = |edges: &[Edge]| -> Vec<String> {
                edges.iter().map(|edge| edge.name.clone()).collect()
            };
            assert_eq!(names(&left_edges), names(&right_edges), "below {path}");
            for (left_edge, right_edge) in left_edges.iter().zip(&right_edges) {
                let path = format!("{path} > {}", left_edge.name);
                match (&left_edge.target, &right_edge.target) {
                    (EdgeTarget::Package(left_id), EdgeTarget::Package(right_id)) => {
                        let version = |resolution: &PeerResolution, id: &NodeId| {
                            let artifact = &resolution.graph.nodes[id].artifact;
                            (artifact.name.clone(), artifact.version.clone())
                        };
                        assert_eq!(version(left, left_id), version(right, right_id), "{path}");
                        if seen.insert((left_id.clone(), right_id.clone())) {
                            pending.push((
                                path,
                                edges_of(left, left_id),
                                edges_of(right, right_id),
                            ));
                        }
                    }
                    (left_target, right_target) => assert_eq!(left_target, right_target, "{path}"),
                }
            }
        }
    }

    /// A small random graph: packages `p0`…`p5` in two versions, depending on packages and
    /// declaring peers, some without a candidate, installed for three importers.
    fn random_graph(seed: u64) -> ResolutionGraph {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut below = move |limit: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 33) as usize % limit
        };
        const NAMES: usize = 6;
        let mut builder = GraphBuilder::new();
        for name in 0..NAMES {
            for version in 1..=2 {
                let mut dependencies = Vec::new();
                let mut peers = Vec::new();
                for other in (0..NAMES).filter(|other| *other != name) {
                    let target = format!("p{other}@{}.0.0", 1 + below(2));
                    // Dependency cycles through peers can grow ids without end, so dependencies
                    // only lead to higher names; peers go both ways.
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

    #[test]
    fn test_sharing_instances_never_changes_what_an_importer_gets() {
        for seed in 1..=500 {
            let graph = random_graph(seed);
            let shared = resolve_peers(&graph);
            for id in graph.importers.keys() {
                let mut alone = graph.clone();
                for (other, importer) in &mut alone.importers {
                    if other != id {
                        importer.dependencies.clear();
                    }
                }
                assert_same_tree(id, &shared, &resolve_peers(&alone));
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

            let (forward, backward) = (resolve_peers(&graph), resolve_peers(&reversed));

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

        let resolution = resolve_peers(&graph);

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

        let resolution = resolve_peers(&graph);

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
}
