use std::collections::{BTreeMap, BTreeSet, HashSet};

use node_semver::{Range, Version};
use resolver::{
    DependencyKind, Edge, EdgeTarget, GraphImporter, NodeId, PeerDependency, ResolutionGraph,
    ResolvedNode,
};

pub(crate) struct PeerResolution {
    pub graph: ResolutionGraph,
    pub warnings: Vec<String>,
}

/// Rewrites the graph so every package sees its peers. A package's peer resolves from its
/// parent's `node_modules` — the parent's dependencies and the parent's own peers — falling back
/// to the importer's dependencies, and to the peer's own resolution when nobody provides it. A
/// package whose peers resolve differently in two places becomes two instances, identified as
/// `<id>_<peer id>…`, so each gets its own virtual store entry.
///
/// Because a package's scope is exactly its own dependencies and resolved peers, its instance id
/// determines everything below it, which is what makes memoizing by instance sound.
pub(crate) fn resolve_peers(graph: &ResolutionGraph) -> PeerResolution {
    let mut resolver = PeerResolver {
        source: graph,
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

    PeerResolution {
        graph: ResolutionGraph {
            importers,
            nodes: resolver.instances,
        },
        warnings: resolver.warnings.into_iter().collect(),
    }
}

struct PeerResolver<'g> {
    source: &'g ResolutionGraph,
    instances: BTreeMap<NodeId, ResolvedNode>,
    in_progress: HashSet<NodeId>,
    /// `(scope, name)` pairs whose instance is being worked out, to stop siblings that are each
    /// other's peers from recursing forever.
    resolving: HashSet<(usize, String)>,
    warnings: BTreeSet<String>,
    next_scope_id: usize,
}

/// One `node_modules` directory: the owner's dependency edges and its resolved peers.
struct Scope<'g> {
    id: usize,
    dependencies: &'g [Edge],
    peers: BTreeMap<String, NodeId>,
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
        peers: BTreeMap<String, NodeId>,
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
        peers: BTreeMap<String, NodeId>,
    ) -> NodeId {
        let instance_id = source_id.with_peers(peers.values());
        let is_known = self.instances.contains_key(&instance_id);
        if is_known || !self.in_progress.insert(instance_id.clone()) {
            return instance_id;
        }

        let child_scope = self.new_scope(&node.dependencies, peers.clone());
        let mut dependencies = self.instances_of(&child_scope, root_scope);
        dependencies.extend(peers.into_iter().map(|(name, target)| Edge {
            name,
            spec: None,
            target: EdgeTarget::Package(target),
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

    fn resolve_node_peers(
        &mut self,
        scope: &Scope<'g>,
        root_scope: &Scope<'g>,
        node_id: &NodeId,
        node: &ResolvedNode,
    ) -> BTreeMap<String, NodeId> {
        let mut resolved = BTreeMap::new();
        for peer in &node.peers {
            let Some((target, version)) = self.resolve_peer(scope, root_scope, peer) else {
                if !peer.optional {
                    self.warnings.insert(format!(
                        "{node_id} needs peer {}@{}, which could not be resolved",
                        peer.name, peer.range
                    ));
                }
                continue;
            };
            self.check_range(node_id, peer, &version);
            resolved.insert(peer.name.clone(), target);
        }
        resolved
    }

    /// The parent's dependency or peer of that name, then the importer's, then the peer's own
    /// resolution (npm ≥ 7 installs missing peers); optional peers are only ever provided.
    /// Returns the peer's instance and version.
    fn resolve_peer(
        &mut self,
        scope: &Scope<'g>,
        root_scope: &Scope<'g>,
        peer: &PeerDependency,
    ) -> Option<(NodeId, String)> {
        if let Some(target) = scope.peers.get(&peer.name) {
            return Some((target.clone(), self.version_of(target)?));
        }
        for candidate_scope in [scope, root_scope] {
            let provided = candidate_scope
                .dependencies
                .iter()
                .find(|edge| edge.name == peer.name)
                .and_then(|edge| edge.target.package());
            if let Some(source_id) = provided {
                let version = self.version_of(source_id)?;
                let instance = self.instance(candidate_scope, root_scope, &peer.name, source_id);
                return Some((instance, version));
            }
        }

        let candidate = peer.candidate.as_ref()?;
        let version = self.version_of(candidate)?;
        let instance = self.instance(scope, root_scope, &peer.name, candidate);
        Some((instance, version))
    }

    /// The version behind a source node or an instance built from one.
    fn version_of(&self, id: &NodeId) -> Option<String> {
        self.source
            .nodes
            .get(id)
            .or_else(|| self.instances.get(id))
            .map(|node| node.artifact.version.clone())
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

#[cfg(test)]
mod tests {
    use super::*;
    use lockfile::ROOT_IMPORTER;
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

        fn roots(mut self, roots: &[&str]) -> ResolutionGraph {
            self.graph
                .importers
                .insert(ROOT_IMPORTER.to_string(), importer(roots));
            self.graph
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

    fn edge(target: &str) -> Edge {
        Edge {
            name: target.rsplit_once('@').unwrap().0.to_string(),
            spec: None,
            target: EdgeTarget::Package(node_id(target)),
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
        let packages = GraphBuilder::new()
            .package("react@18.3.1", &[], &[])
            .package("react@19.2.0", &[], &[])
            .package("query@5.0.0", &[], &[("react", "*", Some("react@19.2.0"))]);
        let graph = ResolutionGraph {
            importers: BTreeMap::from([
                (
                    "apps/admin".to_string(),
                    importer(&["react@19.2.0", "query@5.0.0"]),
                ),
                (
                    "apps/web".to_string(),
                    importer(&["react@18.3.1", "query@5.0.0"]),
                ),
            ]),
            ..packages.graph
        };

        let resolution = resolve_peers(&graph);

        let query_of = |id: &str| target_id(&resolution.graph.importers[id].dependencies[1]);
        assert_eq!(query_of("apps/admin"), "query@5.0.0_react@19.2.0");
        assert_eq!(query_of("apps/web"), "query@5.0.0_react@18.3.1");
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
