use std::collections::BTreeMap;
use std::fmt::Display;
use std::path::PathBuf;

use contract::Result;
use package::PackageJson;

use crate::ResolvedArtifact;

/// Identifies one resolved package version: `name@version`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(String);

impl NodeId {
    pub fn new(name: &str, version: &str) -> Self {
        Self(format!("{name}@{version}"))
    }

    /// Stands for the workspace package in `dir` where an instance id names a peer it provides.
    pub fn workspace(name: &str, dir: &str) -> Self {
        Self(format!("{name}@workspace:{dir}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The id of this package resolved with `peers`, as `<id>_<peer id>_<peer id>…` in peer-name
    /// order; the plain id when there are none.
    pub fn with_peers<'a>(&self, peers: impl IntoIterator<Item = &'a NodeId>) -> Self {
        let mut id = self.0.clone();
        for peer in peers {
            id.push('_');
            id.push_str(&peer.0);
        }
        Self(id)
    }
}

impl Display for NodeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DependencyKind {
    Production,
    Development,
    Peer,
    /// `optionalDependencies`: skipped when unsupported on the host or failing to install.
    Optional,
}

/// What a dependency resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EdgeTarget {
    Package(NodeId),
    /// Another package of the workspace, by its importer id.
    Importer(String),
}

impl EdgeTarget {
    pub fn package(&self) -> Option<&NodeId> {
        match self {
            Self::Package(id) => Some(id),
            Self::Importer(_) => None,
        }
    }
}

/// A dependency as its dependent declared it, and what it resolved to.
#[derive(Debug, Clone)]
pub struct Edge {
    /// The name the dependent requires it by — the alias for `npm:` specs.
    pub name: String,
    pub spec: Option<String>,
    pub target: EdgeTarget,
    pub kind: DependencyKind,
}

#[derive(Debug, Clone)]
pub struct ResolvedNode {
    pub artifact: ResolvedArtifact,
    /// Dependencies, plus `Peer` edges once peers are resolved.
    pub dependencies: Vec<Edge>,
    pub peers: Vec<PeerDependency>,
}

/// A peer a package declares. `candidate` is what the peer range resolves to on its own, used
/// when nothing above the package provides it; optional peers have none.
#[derive(Debug, Clone)]
pub struct PeerDependency {
    pub name: String,
    pub range: String,
    pub optional: bool,
    pub candidate: Option<NodeId>,
}

/// A package being installed for: the project itself, or one package of a workspace.
#[derive(Debug, Clone)]
pub struct GraphImporter {
    /// Absolute.
    pub dir: PathBuf,
    pub manifest: PackageJson,
    pub dependencies: Vec<Edge>,
}

/// The full dependency tree of an install: the importers with their own dependencies, and every
/// package version they pull in, each listing the edges to its own dependencies.
#[derive(Debug, Clone, Default)]
pub struct ResolutionGraph {
    /// Keyed by directory relative to the workspace root; `.` is the root, or a lone project.
    pub importers: BTreeMap<String, GraphImporter>,
    pub nodes: BTreeMap<NodeId, ResolvedNode>,
}

impl ResolutionGraph {
    pub fn node(&self, id: &NodeId) -> Result<&ResolvedNode> {
        self.nodes
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("{id} is missing from the resolution graph"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_node_id_is_name_at_version() {
        assert_eq!(
            NodeId::new("@types/node", "22.0.0").to_string(),
            "@types/node@22.0.0"
        );
    }

    #[test]
    fn test_node_id_with_peers() {
        let query = NodeId::new("@tanstack/react-query", "5.90.10");
        let react = NodeId::new("react", "19.2.0");
        assert_eq!(
            query.with_peers([&react]).to_string(),
            "@tanstack/react-query@5.90.10_react@19.2.0"
        );
        assert_eq!(query.with_peers([]), query);
    }

    #[test]
    fn test_workspace_node_id_names_the_directory() {
        let ui = NodeId::workspace("@acme/ui", "packages/ui");
        assert_eq!(ui.to_string(), "@acme/ui@workspace:packages/ui");
    }

    #[test]
    fn test_only_package_targets_have_a_node() {
        let ms = NodeId::new("ms", "2.1.3");
        assert_eq!(EdgeTarget::Package(ms.clone()).package(), Some(&ms));
        assert_eq!(
            EdgeTarget::Importer("packages/ui".to_string()).package(),
            None
        );
    }

    #[test]
    fn test_a_missing_node_is_an_error() {
        let graph = ResolutionGraph::default();

        let error = graph.node(&NodeId::new("ms", "2.1.3")).unwrap_err();

        assert_eq!(
            error.to_string(),
            "ms@2.1.3 is missing from the resolution graph"
        );
    }
}
