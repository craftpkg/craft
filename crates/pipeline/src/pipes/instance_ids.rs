use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use resolver::{EdgeTarget, NodeId, ResolutionGraph, short_hash};

use super::lock::lock_key;

/// Names package instances while a workspace's peers are resolved. Readable ids leave things
/// out (the name an aliased peer goes by, which package a peer's peer belongs to), so two
/// different instances could read the same. Instances therefore carry exact ids until all are
/// known; only those that would read the same are then told apart by a hash.
#[derive(Default)]
pub(crate) struct InstanceIds {
    /// Exact id → readable id.
    readable: HashMap<NodeId, NodeId>,
}

impl InstanceIds {
    /// The id of `package` with `peers` of its own and `importer_peers` taken from the importer
    /// by packages below it, both by name. Equal only for equal arguments.
    pub fn exact(
        &mut self,
        package: &NodeId,
        peers: &BTreeMap<&str, NodeId>,
        importer_peers: &BTreeMap<&str, NodeId>,
    ) -> NodeId {
        let own_labels = peers
            .iter()
            .map(|(name, id)| NodeId::new(name, &format!("({id})")));
        let importer_labels = importer_peers
            .iter()
            .map(|(name, id)| NodeId::new(&format!("importer:{name}"), &format!("({id})")));
        let labels: Vec<NodeId> = own_labels.chain(importer_labels).collect();
        let exact = package.with_peers(&labels);

        if !self.readable.contains_key(&exact) {
            let own: Vec<&NodeId> = peers
                .values()
                .map(|id| self.readable.get(id).unwrap_or(id))
                .collect();
            let from_importer = importer_peers.values().filter(|id| !own.contains(id));
            let readable = package.with_peers(own.iter().copied().chain(from_importer));
            self.readable.insert(exact.clone(), readable);
        }
        exact
    }

    /// Replaces every exact id in `graph` by its readable one, with a hash where several
    /// instances share it. `root` is left out of the hash so that it is the same everywhere.
    pub fn make_readable(&self, graph: ResolutionGraph, root: &Path) -> ResolutionGraph {
        let mut uses: HashMap<&NodeId, usize> = HashMap::new();
        for readable in self.readable.values() {
            *uses.entry(readable).or_default() += 1;
        }
        let final_ids: HashMap<&NodeId, NodeId> = self
            .readable
            .iter()
            .map(|(exact, readable)| {
                let is_unique = uses[readable] == 1;
                let id = if is_unique {
                    readable.clone()
                } else {
                    let hash = short_hash(&lock_key(exact, root));
                    readable.with_peers([&NodeId::new("instance", &hash)])
                };
                (exact, id)
            })
            .collect();
        renamed(graph, &final_ids)
    }
}

fn renamed(mut graph: ResolutionGraph, ids: &HashMap<&NodeId, NodeId>) -> ResolutionGraph {
    let importer_edges = graph
        .importers
        .values_mut()
        .flat_map(|importer| &mut importer.dependencies);
    let package_edges = graph
        .nodes
        .values_mut()
        .flat_map(|node| &mut node.dependencies);
    for edge in importer_edges.chain(package_edges) {
        let new_id = edge.target.package().and_then(|id| ids.get(id));
        if let Some(id) = new_id {
            edge.target = EdgeTarget::Package(id.clone());
        }
    }
    graph.nodes = graph
        .nodes
        .into_iter()
        .map(|(id, node)| (ids.get(&id).cloned().unwrap_or(id), node))
        .collect();
    graph
}
