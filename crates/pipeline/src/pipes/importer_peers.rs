use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use resolver::{Edge, EdgeTarget, NodeId, ResolutionGraph};

/// Which peers the packages below each package may look for in the importer, because nothing in
/// between provides them. They are why one package can need several instances in a workspace.
/// Known before resolving, so it includes every fallback a peer has, used or not.
pub(crate) struct ImporterPeers<'g> {
    graph: &'g ResolutionGraph,
    /// Per package, the peer names packages below it look up in the importer.
    escaping: HashMap<&'g NodeId, BTreeSet<&'g str>>,
}

impl<'g> ImporterPeers<'g> {
    pub fn new(graph: &'g ResolutionGraph) -> Self {
        let losing_peers = packages_that_can_lose_peers(graph);
        let mut escaping = HashMap::new();
        let mut children = HashMap::new();
        for (id, node) in &graph.nodes {
            let resolved_here: BTreeSet<&NodeId> = node
                .dependencies
                .iter()
                .filter_map(|edge| edge.target.package())
                .flat_map(|dependency| with_candidates(graph, dependency, &node.dependencies))
                .collect();
            let mut provided: BTreeSet<&str> = names_of(&node.dependencies).collect();
            if !losing_peers.contains(id) {
                provided.extend(peer_names(graph, id));
            }
            let own: BTreeSet<&str> = resolved_here
                .iter()
                .flat_map(|package| peer_names(graph, package))
                .filter(|name| !provided.contains(name))
                .collect();
            escaping.insert(id, own);
            children.insert(id, resolved_here);
        }

        // Dependencies can form cycles, so names travel up until nothing changes.
        let mut has_changed = true;
        while has_changed {
            has_changed = false;
            for (id, packages) in &children {
                let from_below: BTreeSet<&str> = packages
                    .iter()
                    .filter_map(|package| escaping.get(package))
                    .flatten()
                    .copied()
                    .collect();
                let names = escaping.entry(*id).or_default();
                let known = names.len();
                names.extend(from_below);
                has_changed |= names.len() > known;
            }
        }
        Self { graph, escaping }
    }

    /// The importer's dependencies that decide what is below `package`, by name. Each one's own
    /// peers come from the importer too, so those are followed.
    pub fn below(
        &self,
        package: &NodeId,
        importer_dependencies: &'g [Edge],
    ) -> BTreeMap<&'g str, &'g EdgeTarget> {
        let mut taken = BTreeMap::new();
        let mut looked_up = HashSet::new();
        let mut pending: Vec<&str> = self.escaping_from(package).collect();
        while let Some(name) = pending.pop() {
            if !looked_up.insert(name) {
                continue;
            }
            let Some(edge) = importer_dependencies.iter().find(|edge| edge.name == name) else {
                continue;
            };
            taken.insert(name, &edge.target);
            let Some(id) = edge.target.package() else {
                continue;
            };
            for package in with_candidates(self.graph, id, importer_dependencies) {
                pending.extend(peer_names(self.graph, package));
                pending.extend(self.escaping_from(package));
            }
        }
        taken
    }

    fn escaping_from(&self, package: &NodeId) -> impl Iterator<Item = &'g str> {
        self.escaping.get(package).into_iter().flatten().copied()
    }
}

/// `package`, plus every package that may be installed beside it because nobody provides a peer:
/// its peers' candidates, and theirs. Peers in `siblings` never fall back to a candidate.
fn with_candidates<'g>(
    graph: &'g ResolutionGraph,
    package: &'g NodeId,
    siblings: &[Edge],
) -> BTreeSet<&'g NodeId> {
    let mut found = BTreeSet::new();
    let mut pending = vec![package];
    while let Some(id) = pending.pop() {
        if !found.insert(id) {
            continue;
        }
        let peers = graph.nodes.get(id).into_iter().flat_map(|node| &node.peers);
        let missing = peers.filter(|peer| siblings.iter().all(|edge| edge.name != peer.name));
        pending.extend(missing.filter_map(|peer| peer.candidate.as_ref()));
    }
    found
}

/// Packages that can end up without peers they were offered. Packages that are each other's peers
/// would nest forever, so resolving stops at a name already being resolved and leaves that
/// instance without peers; the packages below it then look for them in the importer.
fn packages_that_can_lose_peers(graph: &ResolutionGraph) -> HashSet<&NodeId> {
    let mut packages_by_name: HashMap<&str, BTreeSet<&NodeId>> = HashMap::new();
    let importer_edges = graph
        .importers
        .values()
        .flat_map(|importer| &importer.dependencies);
    let package_edges = graph.nodes.values().flat_map(|node| &node.dependencies);
    let dependencies = importer_edges
        .chain(package_edges)
        .filter_map(|edge| Some((edge.name.as_str(), edge.target.package()?)));
    let candidates = graph
        .nodes
        .values()
        .flat_map(|node| &node.peers)
        .filter_map(|peer| Some((peer.name.as_str(), peer.candidate.as_ref()?)));
    for (name, package) in dependencies.chain(candidates) {
        packages_by_name.entry(name).or_default().insert(package);
    }

    let peers_of_name = |name: &str| -> Vec<&str> {
        let packages = packages_by_name.get(name).into_iter().flatten();
        packages.flat_map(|id| peer_names(graph, id)).collect()
    };
    packages_by_name
        .iter()
        .filter(|(name, _)| {
            let mut reached = HashSet::new();
            let mut pending = peers_of_name(name);
            while let Some(peer) = pending.pop() {
                if reached.insert(peer) {
                    pending.extend(peers_of_name(peer));
                }
            }
            reached.contains(*name)
        })
        .flat_map(|(_, packages)| packages.iter().copied())
        .collect()
}

fn names_of(dependencies: &[Edge]) -> impl Iterator<Item = &str> {
    dependencies.iter().map(|edge| edge.name.as_str())
}

fn peer_names<'g>(graph: &'g ResolutionGraph, package: &NodeId) -> impl Iterator<Item = &'g str> {
    let peers = graph
        .nodes
        .get(package)
        .into_iter()
        .flat_map(|node| &node.peers);
    peers.map(|peer| peer.name.as_str())
}
