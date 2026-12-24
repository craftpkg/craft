use std::collections::{BTreeSet, HashMap, HashSet};

use resolver::{DependencyKind, Edge, NodeId, ResolutionGraph};

/// The names of the peers that packages below each instance of `resolved` got from the importer in
/// `importer_of`. Read off the finished tree, so a peer's fallback only counts where it is used:
/// which fallback a peer has depends on what is locked, and ids must not.
pub(crate) fn taken_peers<'a>(
    source: &'a ResolutionGraph,
    resolved: &'a ResolutionGraph,
    importer_of: &HashMap<&'a NodeId, &'a str>,
) -> HashMap<&'a NodeId, BTreeSet<&'a str>> {
    let mut places: Vec<Place> = importer_of.keys().map(|id| Place::parent(id)).collect();
    let mut known: HashSet<Place> = places.iter().copied().collect();
    let mut taken: HashMap<Place, BTreeSet<&str>> = HashMap::new();
    let mut found_below: HashMap<Place, Vec<Place>> = HashMap::new();
    let mut pending: Vec<(Place, &str)> = Vec::new();
    while let Some(place) = places.pop() {
        let importer = place
            .beside_importer
            .or(importer_of.get(place.instance).copied());
        let Some(importer) = importer else {
            continue;
        };
        let lookups = Lookups::from(
            place,
            &source.importers[importer].dependencies,
            importer,
            resolved,
        );
        pending.extend(lookups.names.into_iter().map(|name| (place, name)));
        for lower in lookups.places {
            found_below.entry(lower).or_default().push(place);
            if known.insert(lower) {
                places.push(lower);
            }
        }
    }

    while let Some((place, name)) = pending.pop() {
        if taken.entry(place).or_default().insert(name) {
            let above = found_below.get(&place).into_iter().flatten();
            pending.extend(above.map(|upper| (*upper, name)));
        }
    }
    taken
        .into_iter()
        .filter(|(place, _)| place.beside_importer.is_none())
        .map(|(place, names)| (place.instance, names))
        .collect()
}

/// Where peers are looked up from.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Place<'a> {
    instance: &'a NodeId,
    /// Set when the lookups are the instance's own, made as a dependency of that importer. They
    /// are those of the packages below the instance otherwise.
    beside_importer: Option<&'a str>,
}

impl<'a> Place<'a> {
    fn parent(instance: &'a NodeId) -> Self {
        Self {
            instance,
            beside_importer: None,
        }
    }
}

#[derive(Default)]
struct Lookups<'a> {
    /// The peers the importer provided.
    names: BTreeSet<&'a str>,
    /// Places whose lookups happen here as well.
    places: Vec<Place<'a>>,
}

impl<'a> Lookups<'a> {
    fn from(
        place: Place<'a>,
        importer_dependencies: &[Edge],
        importer: &'a str,
        resolved: &'a ResolutionGraph,
    ) -> Self {
        let edges_of = |id: &NodeId| -> &'a [Edge] {
            let node = resolved.nodes.get(id);
            node.map_or(&[], |node| &node.dependencies)
        };
        let is_peer = |edge: &Edge| edge.kind == DependencyKind::Peer;
        let (siblings, mut pending): (&[Edge], Vec<&NodeId>) = match place.beside_importer {
            Some(_) => (&[], vec![place.instance]),
            None => {
                let siblings = edges_of(place.instance);
                let own = siblings.iter().filter(|edge| !is_peer(edge));
                (
                    siblings,
                    own.filter_map(|edge| edge.target.package()).collect(),
                )
            }
        };

        let mut lookups = Self::default();
        let mut seen = HashSet::new();
        while let Some(package) = pending.pop() {
            if !seen.insert(package) {
                continue;
            }
            lookups.places.push(Place::parent(package));
            for peer in edges_of(package).iter().filter(|edge| is_peer(edge)) {
                let named_like_it = |edge: &&Edge| edge.name == peer.name;
                let sibling = siblings.iter().find(named_like_it);
                // The instance's own peers are part of its id already.
                if sibling.is_some_and(is_peer) {
                    continue;
                }
                let is_from_importer = sibling.is_none()
                    && importer_dependencies
                        .iter()
                        .any(|edge| edge.name == peer.name);
                if is_from_importer {
                    lookups.names.insert(&peer.name);
                    lookups
                        .places
                        .extend(peer.target.package().map(|instance| Place {
                            instance,
                            beside_importer: Some(importer),
                        }));
                } else {
                    pending.extend(peer.target.package());
                }
            }
        }
        lookups
    }
}
