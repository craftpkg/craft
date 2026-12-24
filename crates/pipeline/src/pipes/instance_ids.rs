use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use resolver::{EdgeTarget, NodeId, ResolutionGraph, short_hash};

use super::lock::lock_key;
use super::peers::target_id;
use super::taken_peers::taken_peers;

/// Names package instances while a workspace's peers are resolved. While resolving, an instance
/// is told apart by every peer that packages below it might take from the importer, which can be
/// more than they do take. The ids written to craft.lock come from the finished tree instead: they
/// cover only the peers taken, so equal trees get equal ids however they were found.
#[derive(Default)]
pub(crate) struct InstanceIds<'g> {
    instances: HashMap<NodeId, Instance<'g>>,
}

struct Instance<'g> {
    package: NodeId,
    peers: BTreeMap<String, NodeId>,
    /// The first importer that needed it. Any other one provides the same peers to it.
    importer: &'g str,
}

/// Both ids of an instance that depend only on its tree.
#[derive(Clone)]
struct TreeIds {
    /// Equal only for equal trees.
    exact: NodeId,
    /// What craft.lock shows. It leaves things out (the name an aliased peer goes by, which
    /// package a peer's peer belongs to), so two different instances could read the same.
    readable: NodeId,
}

impl<'g> InstanceIds<'g> {
    /// The id of `package` below `importer` with `peers` of its own and `importer_peers` that
    /// packages below it may take from the importer, both by name. Equal only for equal arguments,
    /// the importer aside.
    pub fn while_resolving(
        &mut self,
        package: &NodeId,
        peers: &BTreeMap<&str, NodeId>,
        importer_peers: &BTreeMap<&str, NodeId>,
        importer: &'g str,
    ) -> NodeId {
        let own = peers.iter().map(|(name, id)| (*name, id));
        let id = exact_id(package, own, importer_peers);
        self.instances
            .entry(id.clone())
            .or_insert_with(|| Instance {
                package: package.clone(),
                peers: peers
                    .iter()
                    .map(|(name, id)| (name.to_string(), id.clone()))
                    .collect(),
                importer,
            });
        id
    }

    /// Gives every instance in `resolved` its final id, with a hash where different ones would
    /// read the same. Instances whose trees turn out to be equal become one. `root` is left out of
    /// the hash so that it is the same everywhere.
    pub fn finish(
        &self,
        source: &ResolutionGraph,
        resolved: ResolutionGraph,
        root: &Path,
    ) -> ResolutionGraph {
        let final_ids = {
            let tree_ids = self.tree_ids(source, &resolved);
            let mut trees: HashMap<&NodeId, HashSet<&NodeId>> = HashMap::new();
            for ids in tree_ids.values() {
                trees.entry(&ids.readable).or_default().insert(&ids.exact);
            }
            let final_id = |ids: &TreeIds| {
                let is_unique = trees[&ids.readable].len() == 1;
                if is_unique {
                    return ids.readable.clone();
                }
                let hash = short_hash(&lock_key(&ids.exact, root));
                ids.readable.with_peers([&NodeId::new("instance", &hash)])
            };
            tree_ids
                .iter()
                .map(|(id, ids)| ((*id).clone(), final_id(ids)))
                .collect()
        };
        renamed(resolved, &final_ids)
    }

    fn tree_ids<'a>(
        &'a self,
        source: &'a ResolutionGraph,
        resolved: &'a ResolutionGraph,
    ) -> HashMap<&'a NodeId, TreeIds> {
        let importer_of = self
            .instances
            .iter()
            .map(|(id, instance)| (id, instance.importer))
            .collect();
        let mut namer = TreeNamer {
            source,
            instances: &self.instances,
            taken: taken_peers(source, resolved, &importer_of),
            known: HashMap::new(),
        };
        for id in self.instances.keys() {
            namer.ids_of(id);
        }
        namer.known
    }
}

struct TreeNamer<'a> {
    source: &'a ResolutionGraph,
    instances: &'a HashMap<NodeId, Instance<'a>>,
    taken: HashMap<&'a NodeId, BTreeSet<&'a str>>,
    known: HashMap<&'a NodeId, TreeIds>,
}

impl<'a> TreeNamer<'a> {
    /// The ids of an instance, built from those of its own peers.
    fn ids_of(&mut self, id: &'a NodeId) -> TreeIds {
        if let Some(ids) = self.known.get(id) {
            return ids.clone();
        }
        let Some(instance) = self.instances.get(id) else {
            return TreeIds {
                exact: id.clone(),
                readable: id.clone(),
            };
        };
        let own: BTreeMap<&str, TreeIds> = instance
            .peers
            .iter()
            .map(|(name, peer)| (name.as_str(), self.ids_of(peer)))
            .collect();
        let from_importer: BTreeMap<&str, NodeId> = self.source.importers[instance.importer]
            .dependencies
            .iter()
            .filter(|edge| {
                let taken = self.taken.get(id);
                taken.is_some_and(|names| names.contains(edge.name.as_str()))
            })
            .map(|edge| (edge.name.as_str(), target_id(&edge.name, &edge.target)))
            .collect();

        let own_exact = own.iter().map(|(name, ids)| (*name, &ids.exact));
        let own_readable: Vec<&NodeId> = own.values().map(|ids| &ids.readable).collect();
        let others = from_importer
            .values()
            .filter(|id| !own_readable.contains(id));
        let ids = TreeIds {
            exact: exact_id(&instance.package, own_exact, &from_importer),
            readable: instance
                .package
                .with_peers(own_readable.iter().copied().chain(others)),
        };
        self.known.insert(id, ids.clone());
        ids
    }
}

/// `package` with `peers` of its own and `importer_peers`, each labelled with its name.
fn exact_id<'a>(
    package: &NodeId,
    peers: impl IntoIterator<Item = (&'a str, &'a NodeId)>,
    importer_peers: &BTreeMap<&str, NodeId>,
) -> NodeId {
    let own_labels = peers
        .into_iter()
        .map(|(name, id)| NodeId::new(name, &format!("({id})")));
    let importer_labels = importer_peers
        .iter()
        .map(|(name, id)| NodeId::new(&format!("importer:{name}"), &format!("({id})")));
    let labels: Vec<NodeId> = own_labels.chain(importer_labels).collect();
    package.with_peers(&labels)
}

fn renamed(mut graph: ResolutionGraph, ids: &HashMap<NodeId, NodeId>) -> ResolutionGraph {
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
