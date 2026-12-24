use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use lockfile::{
    Importer, LOCAL_LINK_PREFIX, LockedDependency, LockedPackage, LockedSource, Lockfile,
};
use resolver::{
    ArtifactSource, DependencyKind, EdgeTarget, GraphImporter, NodeId, ResolutionGraph,
    ResolvedArtifact,
};

/// Importer id → dependency name → the spec its package.json lists.
pub type Specifiers = BTreeMap<String, HashMap<String, String>>;

/// The lockfile recording `graph`. `specifiers` can differ from what was requested (`craft add
/// ms` saves `^2.1.3`). Local paths are written relative to `root`, the directory craft.lock is
/// in, so the file is the same on every machine.
pub fn lockfile_from_graph(
    graph: &ResolutionGraph,
    specifiers: &Specifiers,
    root: &Path,
) -> Lockfile {
    let importers = graph
        .importers
        .iter()
        .map(|(id, importer)| {
            let locked = locked_importer(importer, specifiers.get(id), root);
            (id.clone(), locked)
        })
        .collect();

    let packages = graph
        .nodes
        .iter()
        .map(|(id, node)| {
            let mut package = LockedPackage::new(
                &node.artifact.name,
                &node.artifact.version,
                locked_source(&node.artifact, root),
            );
            for edge in &node.dependencies {
                let section = match edge.kind {
                    DependencyKind::Peer => &mut package.peer_dependencies,
                    DependencyKind::Optional => &mut package.optional_dependencies,
                    DependencyKind::Production | DependencyKind::Development => {
                        &mut package.dependencies
                    }
                };
                section.insert(edge.name.clone(), locked_target(&edge.target, root));
            }
            let platform = &node.artifact.platform;
            package.os = platform.os.clone();
            package.cpu = platform.cpu.clone();
            package.libc = platform.libc.clone();
            (lock_key(id, root), package)
        })
        .collect();

    Lockfile::new(importers, packages)
}

fn locked_importer(
    importer: &GraphImporter,
    specifiers: Option<&HashMap<String, String>>,
    root: &Path,
) -> Importer {
    let mut locked = Importer::default();
    for edge in &importer.dependencies {
        let specifier = specifiers
            .and_then(|specifiers| specifiers.get(&edge.name))
            .or(edge.spec.as_ref())
            .cloned()
            .unwrap_or_default();
        let section = match edge.kind {
            DependencyKind::Development => &mut locked.dev_dependencies,
            DependencyKind::Optional => &mut locked.optional_dependencies,
            DependencyKind::Production | DependencyKind::Peer => &mut locked.dependencies,
        };
        section.insert(
            edge.name.clone(),
            LockedDependency {
                specifier,
                version: locked_target(&edge.target, root),
            },
        );
    }
    locked
}

fn locked_target(target: &EdgeTarget, root: &Path) -> String {
    match target {
        EdgeTarget::Package(id) => lock_key(id, root),
        EdgeTarget::Importer(dir) => format!("{LOCAL_LINK_PREFIX}{dir}"),
    }
}

fn locked_source(artifact: &ResolvedArtifact, root: &Path) -> LockedSource {
    let integrity = artifact.integrity.as_ref().map(ToString::to_string);
    match &artifact.source {
        ArtifactSource::Registry { tarball_url } => LockedSource::Registry {
            tarball: tarball_url.clone(),
            integrity,
        },
        ArtifactSource::Tarball { url } => LockedSource::Tarball {
            url: url.clone(),
            integrity,
        },
        ArtifactSource::LocalTarball { path } => LockedSource::LocalTarball {
            path: root_relative(path, root),
            integrity,
        },
        ArtifactSource::Directory { path } => LockedSource::Directory {
            path: root_relative(path, root),
        },
        ArtifactSource::Link { path } => LockedSource::Link {
            path: root_relative(path, root),
        },
        ArtifactSource::Git { url, sha } => LockedSource::Git {
            url: url.clone(),
            commit: sha.clone(),
        },
    }
}

/// Node ids of local packages embed absolute paths; the lockfile keys them relative to its own
/// directory instead, with `/` separators so the file is the same on every platform.
pub(super) fn lock_key(id: &NodeId, root: &Path) -> String {
    let root_prefix = format!("{}/", root.display()).replace('\\', "/");
    id.to_string()
        .replace('\\', "/")
        .replace(&format!("file:{root_prefix}"), "file:")
        .replace(&format!("link:{root_prefix}"), "link:")
}

fn root_relative(path: &Path, root: &Path) -> String {
    fsutil::relative_target(&root.join("package.json"), path)
        .to_string_lossy()
        .replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use lockfile::ROOT_IMPORTER;
    use resolver::{Edge, ResolvedNode};

    fn node(
        name: &str,
        version: &str,
        source: ArtifactSource,
        dependencies: Vec<Edge>,
    ) -> ResolvedNode {
        ResolvedNode {
            artifact: ResolvedArtifact {
                name: name.to_string(),
                version: version.to_string(),
                source,
                integrity: None,
                platform: Default::default(),
                package: None,
            },
            dependencies,
            peers: Vec::new(),
        }
    }

    fn edge(name: &str, target: &NodeId, kind: DependencyKind) -> Edge {
        Edge {
            name: name.to_string(),
            spec: None,
            target: EdgeTarget::Package(target.clone()),
            kind,
        }
    }

    fn importer(dir: &str, dependencies: Vec<Edge>) -> GraphImporter {
        GraphImporter {
            dir: dir.into(),
            manifest: serde_json::from_str("{}").unwrap(),
            dependencies,
        }
    }

    #[test]
    fn test_records_roots_packages_and_peers() {
        let project = Path::new("/work/app");
        let react = NodeId::new("react", "19.2.0");
        let ui = NodeId::new("ui", "1.0.0").with_peers([&react]);
        let local = NodeId::new("local", "file:/work/app/libs/local");
        let registry = |name: &str| ArtifactSource::Registry {
            tarball_url: format!("https://registry.test/{name}.tgz"),
        };

        let graph = ResolutionGraph {
            importers: BTreeMap::from([(
                ROOT_IMPORTER.to_string(),
                importer(
                    "/work/app",
                    vec![
                        edge("ui", &ui, DependencyKind::Production),
                        edge("react", &react, DependencyKind::Production),
                        edge("local", &local, DependencyKind::Development),
                    ],
                ),
            )]),
            nodes: BTreeMap::from([
                (
                    react.clone(),
                    node("react", "19.2.0", registry("react"), vec![]),
                ),
                (
                    ui.clone(),
                    node(
                        "ui",
                        "1.0.0",
                        registry("ui"),
                        vec![edge("react", &react, DependencyKind::Peer)],
                    ),
                ),
                (
                    local.clone(),
                    node(
                        "local",
                        "0.1.0",
                        ArtifactSource::Directory {
                            path: "/work/app/libs/local".into(),
                        },
                        vec![],
                    ),
                ),
            ]),
        };
        let specifiers = Specifiers::from([(
            ROOT_IMPORTER.to_string(),
            HashMap::from([
                ("ui".to_string(), "^1.0.0".to_string()),
                ("react".to_string(), "^19.0.0".to_string()),
                ("local".to_string(), "file:libs/local".to_string()),
            ]),
        )]);

        let lockfile = lockfile_from_graph(&graph, &specifiers, project);

        let root = lockfile.importer(ROOT_IMPORTER).unwrap();
        assert_eq!(root.dependencies["ui"].version, "ui@1.0.0_react@19.2.0");
        assert_eq!(root.dependencies["react"].specifier, "^19.0.0");
        assert_eq!(
            root.dev_dependencies["local"].version,
            "local@file:libs/local"
        );
        assert_eq!(
            lockfile.packages["ui@1.0.0_react@19.2.0"].peer_dependencies["react"],
            "react@19.2.0"
        );
        assert_eq!(
            lockfile.packages["local@file:libs/local"].resolution,
            LockedSource::Directory {
                path: "libs/local".to_string()
            }
        );
    }

    #[test]
    fn test_records_every_importer_and_the_links_between_them() {
        let link = Edge {
            name: "@acme/ui".to_string(),
            spec: Some("workspace:^".to_string()),
            target: EdgeTarget::Importer("packages/ui".to_string()),
            kind: DependencyKind::Production,
        };
        let peer_link = Edge {
            spec: None,
            kind: DependencyKind::Peer,
            ..link.clone()
        };
        let plugin = NodeId::new("plugin", "1.0.0")
            .with_peers([&NodeId::workspace("@acme/ui", "packages/ui")]);
        let registry = ArtifactSource::Registry {
            tarball_url: String::new(),
        };
        let graph = ResolutionGraph {
            importers: BTreeMap::from([
                (
                    "apps/web".to_string(),
                    importer("/work/repo/apps/web", vec![link]),
                ),
                (
                    "packages/ui".to_string(),
                    importer("/work/repo/packages/ui", vec![]),
                ),
            ]),
            nodes: BTreeMap::from([(plugin, node("plugin", "1.0.0", registry, vec![peer_link]))]),
        };

        let lockfile = lockfile_from_graph(&graph, &Specifiers::new(), Path::new("/work/repo"));

        assert_eq!(lockfile.lockfile_version, 2);
        assert_eq!(
            lockfile.importer("apps/web").unwrap().dependencies["@acme/ui"],
            LockedDependency {
                specifier: "workspace:^".to_string(),
                version: "workspace:packages/ui".to_string(),
            }
        );
        assert_eq!(lockfile.importer("packages/ui"), Some(&Importer::default()));
        let plugin = &lockfile.packages["plugin@1.0.0_@acme/ui@workspace:packages/ui"];
        assert_eq!(
            plugin.peer_dependencies["@acme/ui"],
            "workspace:packages/ui"
        );
    }

    #[test]
    fn test_paths_outside_the_root_are_relative_too() {
        assert_eq!(
            root_relative(Path::new("/work/shared/lib"), Path::new("/work/app")),
            "../shared/lib"
        );
    }
}
