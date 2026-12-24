use std::collections::{BTreeMap, BTreeSet};

use super::discover::{Workspace, WorkspacePackage};
use crate::{DependencySection, DependencySpec};

/// How the packages of a workspace depend on each other, from their `package.json` files: an
/// edge for every dependency on another workspace package that links to it locally.
#[derive(Debug, Clone)]
pub struct ProjectGraph {
    dependencies: BTreeMap<String, Vec<ProjectEdge>>,
    dependents: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProjectEdge {
    /// The directory of the package depended on.
    pub dir: String,
    pub section: DependencySection,
}

impl ProjectGraph {
    pub fn new(workspace: &Workspace) -> Self {
        let mut dependencies = BTreeMap::new();
        let mut dependents: BTreeMap<String, Vec<String>> = workspace
            .packages
            .keys()
            .map(|dir| (dir.clone(), Vec::new()))
            .collect();

        for package in workspace.packages.values() {
            let mut edges: Vec<ProjectEdge> = declared_dependencies(package)
                .into_iter()
                .filter_map(|(section, name, spec)| {
                    let target = workspace
                        .local_target(package, &name, &spec)
                        .ok()
                        .flatten()
                        .or_else(|| path_target(workspace, package, &name, &spec))?;
                    Some(ProjectEdge {
                        dir: target.dir.clone(),
                        section,
                    })
                })
                .collect();
            edges.sort();
            edges.dedup();

            let targets: BTreeSet<&String> = edges.iter().map(|edge| &edge.dir).collect();
            for target in targets {
                if let Some(users) = dependents.get_mut(target) {
                    users.push(package.dir.clone());
                }
            }
            dependencies.insert(package.dir.clone(), edges);
        }
        Self {
            dependencies,
            dependents,
        }
    }

    /// The same graph as if the package `dir` didn't exist.
    pub fn without(&self, dir: &str) -> Self {
        let mut graph = self.clone();
        graph.dependencies.remove(dir);
        graph.dependents.remove(dir);
        for edges in graph.dependencies.values_mut() {
            edges.retain(|edge| edge.dir != dir);
        }
        for users in graph.dependents.values_mut() {
            users.retain(|user| user != dir);
        }
        graph
    }

    pub fn dirs(&self) -> impl Iterator<Item = &str> {
        self.dependencies.keys().map(String::as_str)
    }

    pub fn dependencies(&self, dir: &str) -> &[ProjectEdge] {
        self.dependencies.get(dir).map_or(&[], Vec::as_slice)
    }

    /// The packages depending on `dir` directly, sorted.
    pub fn dependents(&self, dir: &str) -> &[String] {
        self.dependents.get(dir).map_or(&[], Vec::as_slice)
    }

    /// Every dependency cycle, as the sorted directories in it. npm allows cycles, so installing
    /// only warns about them; running a task through one is an error.
    pub fn cycles(&self) -> Vec<Vec<String>> {
        let mut cycles: Vec<Vec<String>> = self
            .components()
            .into_iter()
            .filter(|component| component.len() > 1)
            .collect();
        cycles.sort();
        cycles
    }

    /// The packages grouped so each group depends only on earlier ones: what can build in
    /// parallel, level by level. The packages of a cycle share a level.
    pub fn levels(&self) -> Vec<Vec<String>> {
        let mut level_of: BTreeMap<String, usize> = BTreeMap::new();
        let mut levels: Vec<Vec<String>> = Vec::new();
        for component in self.components() {
            let members: BTreeSet<&str> = component.iter().map(String::as_str).collect();
            let level = component
                .iter()
                .flat_map(|dir| self.dependencies(dir))
                .filter(|edge| !members.contains(edge.dir.as_str()))
                .filter_map(|edge| level_of.get(edge.dir.as_str()))
                .map(|level| level + 1)
                .max()
                .unwrap_or(0);
            for dir in &component {
                level_of.insert(dir.clone(), level);
            }
            if levels.len() <= level {
                levels.resize_with(level + 1, Vec::new);
            }
            levels[level].extend(component);
        }
        for level in &mut levels {
            level.sort();
        }
        levels
    }

    /// Strongly connected components in dependency order: every component comes after the ones
    /// it depends on (Tarjan's algorithm).
    fn components(&self) -> Vec<Vec<String>> {
        let mut search = Tarjan {
            graph: self,
            next_index: 0,
            index: BTreeMap::new(),
            low_link: BTreeMap::new(),
            stack: Vec::new(),
            on_stack: BTreeSet::new(),
            components: Vec::new(),
        };
        for dir in self.dirs() {
            if !search.index.contains_key(dir) {
                search.visit(dir);
            }
        }
        search.components
    }
}

struct Tarjan<'a> {
    graph: &'a ProjectGraph,
    next_index: usize,
    index: BTreeMap<&'a str, usize>,
    low_link: BTreeMap<&'a str, usize>,
    stack: Vec<&'a str>,
    on_stack: BTreeSet<&'a str>,
    components: Vec<Vec<String>>,
}

impl<'a> Tarjan<'a> {
    fn visit(&mut self, dir: &'a str) {
        self.index.insert(dir, self.next_index);
        self.low_link.insert(dir, self.next_index);
        self.next_index += 1;
        self.stack.push(dir);
        self.on_stack.insert(dir);

        let graph = self.graph;
        for edge in graph.dependencies(dir) {
            let target = edge.dir.as_str();
            if !self.index.contains_key(target) {
                self.visit(target);
                let low = self.low_link[dir].min(self.low_link[target]);
                self.low_link.insert(dir, low);
            } else if self.on_stack.contains(target) {
                let low = self.low_link[dir].min(self.index[target]);
                self.low_link.insert(dir, low);
            }
        }

        if self.low_link[dir] == self.index[dir] {
            let mut component = Vec::new();
            while let Some(member) = self.stack.pop() {
                self.on_stack.remove(member);
                component.push(member.to_string());
                if member == dir {
                    break;
                }
            }
            component.sort();
            self.components.push(component);
        }
    }
}

fn declared_dependencies(package: &WorkspacePackage) -> Vec<(DependencySection, String, String)> {
    let manifest = &package.manifest;
    let mut declared = Vec::new();
    let sections = [
        (DependencySection::Dependencies, &manifest.dependencies),
        (
            DependencySection::DevDependencies,
            &manifest.dev_dependencies,
        ),
    ];
    for (section, specs) in sections {
        for (name, spec) in specs.iter().flatten() {
            declared.push((section, name.clone(), spec.clone()));
        }
    }
    for (name, spec) in manifest.optional_dependencies() {
        declared.push((DependencySection::OptionalDependencies, name, spec));
    }
    for peer in manifest.peer_dependencies() {
        declared.push((DependencySection::PeerDependencies, peer.name, peer.range));
    }
    declared
}

/// The other member a `file:` or `link:` path points at. It orders the two packages without
/// making the dependency a local link.
fn path_target<'a>(
    workspace: &'a Workspace,
    package: &WorkspacePackage,
    name: &str,
    spec: &str,
) -> Option<&'a WorkspacePackage> {
    match DependencySpec::parse(name, Some(spec)) {
        Ok(DependencySpec::File { path, .. } | DependencySpec::Link { path, .. }) => workspace
            .member_at(package, &path)
            .filter(|target| target.dir != package.dir),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    fn workspace(packages: &[(&str, Value)]) -> (TempDir, Workspace) {
        let root = tempfile::tempdir().unwrap();
        for (dir, manifest) in packages {
            let path = root.path().join(dir);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("package.json"), manifest.to_string()).unwrap();
        }
        let workspace = Workspace::discover(root.path()).unwrap();
        (root, workspace)
    }

    fn targets(graph: &ProjectGraph, dir: &str) -> Vec<(String, DependencySection)> {
        graph
            .dependencies(dir)
            .iter()
            .map(|edge| (edge.dir.clone(), edge.section))
            .collect()
    }

    fn root() -> (&'static str, Value) {
        (".", json!({ "name": "repo", "workspaces": ["packages/*"] }))
    }

    #[test]
    fn test_edges_follow_local_dependencies_of_every_kind() {
        let (_root, workspace) = workspace(&[
            root(),
            ("packages/ui", json!({ "name": "ui", "version": "1.4.0" })),
            (
                "packages/theme",
                json!({ "name": "theme", "version": "2.0.0" }),
            ),
            (
                "packages/icons",
                json!({ "name": "icons", "version": "0.1.0" }),
            ),
            (
                "packages/app",
                json!({
                    "name": "app",
                    "dependencies": { "ui": "workspace:^", "react": "^19.0.0" },
                    "devDependencies": { "icons": "file:../icons" },
                    "optionalDependencies": { "theme": "^2.0.0" },
                    "peerDependencies": { "ui": "^1.0.0" },
                }),
            ),
        ]);

        let graph = ProjectGraph::new(&workspace);

        assert_eq!(
            targets(&graph, "packages/app"),
            [
                (
                    "packages/icons".to_string(),
                    DependencySection::DevDependencies
                ),
                (
                    "packages/theme".to_string(),
                    DependencySection::OptionalDependencies
                ),
                ("packages/ui".to_string(), DependencySection::Dependencies),
                (
                    "packages/ui".to_string(),
                    DependencySection::PeerDependencies
                ),
            ]
        );
        assert_eq!(graph.dependents("packages/ui"), ["packages/app"]);
        assert!(graph.dependents("packages/app").is_empty());
    }

    #[test]
    fn test_ranges_the_local_version_misses_come_from_the_registry() {
        let (_root, workspace) = workspace(&[
            root(),
            ("packages/ui", json!({ "name": "ui", "version": "1.4.0" })),
            ("packages/unversioned", json!({ "name": "unversioned" })),
            (
                "packages/app",
                json!({ "name": "app", "dependencies": {
                    "ui": "^2.0.0",
                    "unversioned": "*",
                } }),
            ),
            (
                "packages/tagged",
                json!({ "name": "tagged", "dependencies": { "ui": "latest" } }),
            ),
        ]);

        let graph = ProjectGraph::new(&workspace);

        assert!(graph.dependencies("packages/app").is_empty());
        assert!(graph.dependencies("packages/tagged").is_empty());
    }

    #[test]
    fn test_edges_follow_aliases_and_paths_to_members_under_other_names() {
        let (_root, workspace) = workspace(&[
            root(),
            ("packages/ui", json!({ "name": "ui", "version": "1.4.0" })),
            ("packages/icons", json!({ "name": "icons" })),
            (
                "packages/app",
                json!({ "name": "app", "dependencies": {
                    "kit": "workspace:ui@*",
                    "glyphs": "link:../icons",
                } }),
            ),
            (
                "packages/broken",
                json!({ "name": "broken", "dependencies": { "ui": "workspace:^2.0.0" } }),
            ),
        ]);

        let graph = ProjectGraph::new(&workspace);

        assert_eq!(
            targets(&graph, "packages/app"),
            [
                (
                    "packages/icons".to_string(),
                    DependencySection::Dependencies
                ),
                ("packages/ui".to_string(), DependencySection::Dependencies),
            ]
        );
        assert!(graph.dependencies("packages/broken").is_empty());
    }

    #[test]
    fn test_levels_order_packages_after_their_dependencies() {
        let (_root, workspace) = workspace(&[
            (
                ".",
                json!({ "name": "repo", "workspaces": ["packages/*"], "devDependencies": { "app": "workspace:*" } }),
            ),
            ("packages/utils", json!({ "name": "utils" })),
            (
                "packages/ui",
                json!({ "name": "ui", "dependencies": { "utils": "workspace:*" } }),
            ),
            (
                "packages/api",
                json!({ "name": "api", "dependencies": { "utils": "workspace:*" } }),
            ),
            (
                "packages/app",
                json!({ "name": "app", "dependencies": { "ui": "workspace:*", "api": "workspace:*" } }),
            ),
        ]);

        let graph = ProjectGraph::new(&workspace);

        assert_eq!(
            graph.levels(),
            [
                vec!["packages/utils"],
                vec!["packages/api", "packages/ui"],
                vec!["packages/app"],
                vec!["."],
            ]
        );
        assert!(graph.cycles().is_empty());
    }

    #[test]
    fn test_cycles_are_found_and_share_a_level() {
        let (_root, workspace) = workspace(&[
            root(),
            (
                "packages/a",
                json!({ "name": "a", "dependencies": { "b": "workspace:*" } }),
            ),
            (
                "packages/b",
                json!({ "name": "b", "dependencies": { "c": "workspace:*" } }),
            ),
            (
                "packages/c",
                json!({ "name": "c", "devDependencies": { "a": "workspace:*" } }),
            ),
            (
                "packages/d",
                json!({ "name": "d", "dependencies": { "a": "workspace:*" } }),
            ),
            (
                "packages/self",
                json!({ "name": "self", "dependencies": { "self": "workspace:*" } }),
            ),
        ]);

        let graph = ProjectGraph::new(&workspace);

        assert_eq!(
            graph.cycles(),
            [vec!["packages/a", "packages/b", "packages/c"]]
        );
        assert_eq!(
            graph.levels(),
            [
                vec![
                    ".",
                    "packages/a",
                    "packages/b",
                    "packages/c",
                    "packages/self"
                ],
                vec!["packages/d"],
            ]
        );
    }
}
