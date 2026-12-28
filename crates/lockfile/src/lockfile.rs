use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::Context as _;
use contract::{LockfileError, Result};
use serde::{Deserialize, Serialize};

pub const LOCKFILE_NAME: &str = "craft.lock";
/// The highest version this craft reads.
pub const LOCKFILE_VERSION: u32 = 2;
const SINGLE_IMPORTER_VERSION: u32 = 1;
/// The importer key of the project itself, or of the workspace root.
pub const ROOT_IMPORTER: &str = ".";
/// Marks a locked version as a link to another importer, followed by that importer's key.
pub const LOCAL_LINK_PREFIX: &str = "workspace:";

/// `craft.lock`: what every dependency resolved to, so installs are reproducible. Maps are
/// sorted and the file is pretty-printed so changes review well.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lockfile {
    pub lockfile_version: u32,
    pub importers: BTreeMap<String, Importer>,
    pub packages: BTreeMap<String, LockedPackage>,
}

/// A project's own dependencies, keyed by the name it requires them by.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Importer {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dependencies: BTreeMap<String, LockedDependency>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dev_dependencies: BTreeMap<String, LockedDependency>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub optional_dependencies: BTreeMap<String, LockedDependency>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LockedDependency {
    /// The spec as written in package.json; a changed specifier invalidates the entry.
    pub specifier: String,
    /// The key of the package it resolved to in [`Lockfile::packages`], or
    /// `workspace:<importer>` for a link to another package of the workspace.
    pub version: String,
}

impl Importer {
    /// Its dependencies of every kind.
    pub fn all_dependencies(&self) -> impl Iterator<Item = (&String, &LockedDependency)> {
        self.dependencies
            .iter()
            .chain(&self.dev_dependencies)
            .chain(&self.optional_dependencies)
    }

    fn lists(&self, name: &str) -> bool {
        self.all_dependencies().any(|(listed, _)| listed == name)
    }
}

impl LockedDependency {
    /// The importer a local link points to: `workspace:packages/ui` → `packages/ui`.
    pub fn local_dir(&self) -> Option<&str> {
        self.version.strip_prefix(LOCAL_LINK_PREFIX)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockedPackage {
    pub name: String,
    pub version: String,
    pub resolution: LockedSource,
    /// Dependency name → package key.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dependencies: BTreeMap<String, String>,
    /// Peer name → package key, as resolved for this instance.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub peer_dependencies: BTreeMap<String, String>,
    /// Optional dependency name → package key, including packages for other platforms, so the
    /// lockfile installs anywhere.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub optional_dependencies: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub os: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cpu: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub libc: Vec<String>,
}

/// Where a package came from. Paths are relative to the directory craft.lock is in.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum LockedSource {
    Registry {
        tarball: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        integrity: Option<String>,
    },
    Tarball {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        integrity: Option<String>,
    },
    LocalTarball {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        integrity: Option<String>,
    },
    Directory {
        path: String,
    },
    Link {
        path: String,
    },
    Git {
        url: String,
        commit: String,
    },
}

impl LockedPackage {
    pub fn new(name: &str, version: &str, resolution: LockedSource) -> Self {
        Self {
            name: name.to_string(),
            version: version.to_string(),
            resolution,
            dependencies: BTreeMap::new(),
            peer_dependencies: BTreeMap::new(),
            optional_dependencies: BTreeMap::new(),
            os: Vec::new(),
            cpu: Vec::new(),
            libc: Vec::new(),
        }
    }
}

impl Default for Lockfile {
    fn default() -> Self {
        Self::new(BTreeMap::new(), BTreeMap::new())
    }
}

impl Lockfile {
    /// Version 1 for a single project, so older versions of craft still read it; version 2 for a
    /// workspace.
    pub fn new(
        importers: BTreeMap<String, Importer>,
        packages: BTreeMap<String, LockedPackage>,
    ) -> Self {
        let lockfile_version = if importers.len() <= 1 {
            SINGLE_IMPORTER_VERSION
        } else {
            LOCKFILE_VERSION
        };
        Self {
            lockfile_version,
            importers,
            packages,
        }
    }

    /// Reads `craft.lock` from `project_dir`; `None` when the project has none yet.
    pub async fn load(project_dir: &Path) -> Result<Option<Self>> {
        let path = project_dir.join(LOCKFILE_NAME);
        let content = match tokio::fs::read_to_string(&path).await {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        Self::parse(&content)
            .with_context(|| format!("failed to read {}", path.display()))
            .map(Some)
    }

    pub fn parse(content: &str) -> Result<Self> {
        let lockfile: Self = serde_json::from_str(content)?;
        if lockfile.lockfile_version > LOCKFILE_VERSION {
            return Err(LockfileError::UnsupportedVersion {
                found: lockfile.lockfile_version,
                supported: LOCKFILE_VERSION,
            }
            .into());
        }
        Ok(lockfile)
    }

    pub fn render(&self) -> Result<String> {
        let mut rendered = serde_json::to_string_pretty(self)?;
        rendered.push('\n');
        Ok(rendered)
    }

    /// Writes `craft.lock` into `project_dir` when its contents changed; returns whether it did.
    pub async fn save(&self, project_dir: &Path) -> Result<bool> {
        let path = project_dir.join(LOCKFILE_NAME);
        let written = fsutil::write_if_changed(&path, self.render()?.as_bytes())
            .await
            .with_context(|| format!("failed to write {}", path.display()))?;
        Ok(written)
    }

    pub fn importer(&self, id: &str) -> Option<&Importer> {
        self.importers.get(id)
    }

    /// Drops `name` from an importer's dependencies, along with every package nothing else
    /// still reaches. Returns whether the importer listed it.
    pub fn remove_dependency(&mut self, importer: &str, name: &str) -> bool {
        let Some(importer) = self.importers.get_mut(importer) else {
            return false;
        };
        let was_dependency = importer.dependencies.remove(name).is_some();
        let was_dev_dependency = importer.dev_dependencies.remove(name).is_some();
        let was_optional_dependency = importer.optional_dependencies.remove(name).is_some();
        self.prune_unreachable();
        was_dependency || was_dev_dependency || was_optional_dependency
    }

    /// The keys of every package the importer's own dependencies lead to. Local links are not
    /// followed into the importers they point to.
    pub fn reachable_from(&self, importer: &str) -> BTreeSet<String> {
        self.reachable(self.importer(importer))
    }

    /// The keys of every package that importers without a dependency called `name` lead to.
    pub fn reachable_without(&self, name: &str) -> BTreeSet<String> {
        let importers = self.importers.values();
        self.reachable(importers.filter(|importer| !importer.lists(name)))
    }

    /// Keeps the importers' own dependencies for which `is_kept`, given the importer and the name,
    /// is true, and the packages they lead to.
    pub fn retain_dependencies(&mut self, is_kept: impl Fn(&str, &str) -> bool) {
        for (id, importer) in &mut self.importers {
            for section in [
                &mut importer.dependencies,
                &mut importer.dev_dependencies,
                &mut importer.optional_dependencies,
            ] {
                section.retain(|name, _| is_kept(id, name));
            }
        }
        self.prune_unreachable();
    }

    fn prune_unreachable(&mut self) {
        let reachable = self.reachable(self.importers.values());
        self.packages.retain(|key, _| reachable.contains(key));
    }

    fn reachable<'a>(
        &'a self,
        importers: impl IntoIterator<Item = &'a Importer>,
    ) -> BTreeSet<String> {
        let mut reachable = BTreeSet::new();
        let mut pending: Vec<&String> = importers
            .into_iter()
            .flat_map(Importer::all_dependencies)
            .map(|(_, dependency)| &dependency.version)
            .collect();
        while let Some(key) = pending.pop() {
            let Some(package) = self.packages.get(key) else {
                continue;
            };
            if !reachable.insert(key.clone()) {
                continue;
            }
            pending.extend(package.dependencies.values());
            pending.extend(package.peer_dependencies.values());
            pending.extend(package.optional_dependencies.values());
        }
        reachable
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Lockfile {
        let mut lockfile = Lockfile::default();
        lockfile.importers.insert(
            ROOT_IMPORTER.to_string(),
            Importer {
                dependencies: BTreeMap::from([(
                    "ui".to_string(),
                    LockedDependency {
                        specifier: "^1.0.0".to_string(),
                        version: "ui@1.0.0_react@19.2.0".to_string(),
                    },
                )]),
                dev_dependencies: BTreeMap::new(),
                optional_dependencies: BTreeMap::new(),
            },
        );
        lockfile.packages.insert(
            "ui@1.0.0_react@19.2.0".to_string(),
            LockedPackage {
                name: "ui".to_string(),
                version: "1.0.0".to_string(),
                resolution: LockedSource::Registry {
                    tarball: "https://registry.npmjs.org/ui/-/ui-1.0.0.tgz".to_string(),
                    integrity: Some("sha512-abc".to_string()),
                },
                dependencies: BTreeMap::new(),
                peer_dependencies: BTreeMap::from([(
                    "react".to_string(),
                    "react@19.2.0".to_string(),
                )]),
                ..LockedPackage::new(
                    "ui",
                    "1.0.0",
                    LockedSource::Directory {
                        path: String::new(),
                    },
                )
            },
        );
        lockfile
    }

    #[test]
    fn test_renders_reviewable_json() {
        let rendered = sample().render().unwrap();
        assert_eq!(
            rendered,
            r#"{
  "lockfileVersion": 1,
  "importers": {
    ".": {
      "dependencies": {
        "ui": {
          "specifier": "^1.0.0",
          "version": "ui@1.0.0_react@19.2.0"
        }
      }
    }
  },
  "packages": {
    "ui@1.0.0_react@19.2.0": {
      "name": "ui",
      "version": "1.0.0",
      "resolution": {
        "type": "registry",
        "tarball": "https://registry.npmjs.org/ui/-/ui-1.0.0.tgz",
        "integrity": "sha512-abc"
      },
      "peerDependencies": {
        "react": "react@19.2.0"
      }
    }
  }
}
"#
        );
    }

    #[test]
    fn test_round_trips() {
        let lockfile = sample();
        assert_eq!(
            Lockfile::parse(&lockfile.render().unwrap()).unwrap(),
            lockfile
        );
    }

    #[test]
    fn test_rejects_newer_versions() {
        let error = Lockfile::parse(r#"{ "lockfileVersion": 9, "importers": {}, "packages": {} }"#)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "craft.lock has lockfileVersion 9, but this craft reads up to 2; upgrade craft"
        );
    }

    #[test]
    fn test_one_importer_renders_version_1() {
        let lockfile = Lockfile::new(
            BTreeMap::from([(ROOT_IMPORTER.to_string(), Importer::default())]),
            BTreeMap::new(),
        );

        assert_eq!(lockfile.lockfile_version, 1);
    }

    #[test]
    fn test_two_importers_render_version_2() {
        let lockfile = Lockfile::new(
            BTreeMap::from([
                (ROOT_IMPORTER.to_string(), Importer::default()),
                ("packages/ui".to_string(), Importer::default()),
            ]),
            BTreeMap::new(),
        );

        assert_eq!(lockfile.lockfile_version, 2);
    }

    #[test]
    fn test_reads_versions_1_and_2_but_not_3() {
        let parse = |version: u32| {
            Lockfile::parse(&format!(
                r#"{{ "lockfileVersion": {version}, "importers": {{}}, "packages": {{}} }}"#
            ))
        };

        assert_eq!(parse(1).unwrap().lockfile_version, 1);
        assert_eq!(parse(2).unwrap().lockfile_version, 2);
        let error = parse(3).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<LockfileError>(),
            Some(LockfileError::UnsupportedVersion {
                found: 3,
                supported: 2
            })
        ));
    }

    #[test]
    fn test_local_links_are_not_package_keys() {
        let root = importer(&[("ui", "workspace:packages/ui"), ("ms", "ms@2.1.3")]);
        let mut lockfile = Lockfile::new(
            BTreeMap::from([
                (ROOT_IMPORTER.to_string(), root),
                ("packages/ui".to_string(), Importer::default()),
            ]),
            BTreeMap::from([package("ms", "2.1.3", &[])]),
        );
        assert_eq!(
            lockfile.reachable_from(ROOT_IMPORTER),
            BTreeSet::from(["ms@2.1.3".to_string()])
        );

        assert!(lockfile.remove_dependency(ROOT_IMPORTER, "ms"));

        assert!(lockfile.packages.is_empty());
        let root = lockfile.importer(ROOT_IMPORTER).unwrap();
        assert_eq!(root.dependencies["ui"].local_dir(), Some("packages/ui"));
    }

    #[test]
    fn test_reachable_from_one_importer() {
        let lockfile = Lockfile::new(
            BTreeMap::from([
                ("a".to_string(), importer(&[("x", "x@1.0.0")])),
                ("b".to_string(), importer(&[("z", "z@1.0.0")])),
            ]),
            BTreeMap::from([
                package("x", "1.0.0", &[("y", "y@1.0.0")]),
                package("y", "1.0.0", &[]),
                package("z", "1.0.0", &[]),
            ]),
        );

        assert_eq!(
            lockfile.reachable_from("a"),
            BTreeSet::from(["x@1.0.0".to_string(), "y@1.0.0".to_string()])
        );
        assert!(lockfile.reachable_from("missing").is_empty());
    }

    #[test]
    fn test_only_workspace_versions_are_local() {
        assert_eq!(locked("workspace:.").local_dir(), Some("."));
        assert_eq!(locked("ms@2.1.3").local_dir(), None);
        assert_eq!(locked("ui@link:libs/ui").local_dir(), None);
    }

    fn locked(version: &str) -> LockedDependency {
        LockedDependency {
            specifier: "*".to_string(),
            version: version.to_string(),
        }
    }

    fn importer(dependencies: &[(&str, &str)]) -> Importer {
        Importer {
            dependencies: dependencies
                .iter()
                .map(|(name, version)| (name.to_string(), locked(version)))
                .collect(),
            ..Importer::default()
        }
    }

    fn package(
        name: &str,
        version: &str,
        dependencies: &[(&str, &str)],
    ) -> (String, LockedPackage) {
        let source = LockedSource::Registry {
            tarball: String::new(),
            integrity: None,
        };
        let mut package = LockedPackage::new(name, version, source);
        package.dependencies = dependencies
            .iter()
            .map(|(name, key)| (name.to_string(), key.to_string()))
            .collect();
        (format!("{name}@{version}"), package)
    }

    #[test]
    fn test_removing_a_dependency_prunes_what_only_it_needed() {
        let mut lockfile = sample();
        let react = LockedPackage {
            name: "react".to_string(),
            version: "19.2.0".to_string(),
            resolution: LockedSource::Registry {
                tarball: String::new(),
                integrity: None,
            },
            ..LockedPackage::new(
                "react",
                "19.2.0",
                LockedSource::Directory {
                    path: String::new(),
                },
            )
        };
        lockfile.packages.insert("react@19.2.0".to_string(), react);

        assert!(!lockfile.remove_dependency(ROOT_IMPORTER, "missing"));
        assert_eq!(lockfile.packages.len(), 2);
        assert!(lockfile.remove_dependency(ROOT_IMPORTER, "ui"));
        assert!(lockfile.packages.is_empty());
    }

    #[test]
    fn test_retaining_dependencies_prunes_what_only_the_others_needed() {
        let mut lockfile = sample();
        let link = LockedDependency {
            specifier: "workspace:*".to_string(),
            version: "workspace:packages/core".to_string(),
        };
        let importer = lockfile.importers.get_mut(ROOT_IMPORTER).unwrap();
        importer.dev_dependencies.insert("core".to_string(), link);

        lockfile.retain_dependencies(|importer, _| importer == ROOT_IMPORTER);
        assert_eq!(lockfile.packages.len(), 1);

        lockfile.retain_dependencies(|_, name| name == "core");
        assert!(lockfile.packages.is_empty());
        let importer = &lockfile.importers[ROOT_IMPORTER];
        assert!(importer.dependencies.is_empty());
        assert_eq!(importer.dev_dependencies.len(), 1);
    }

    #[tokio::test]
    async fn test_load_and_save() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Lockfile::load(dir.path()).await.unwrap(), None);

        assert!(sample().save(dir.path()).await.unwrap());
        assert!(!sample().save(dir.path()).await.unwrap());
        assert_eq!(Lockfile::load(dir.path()).await.unwrap(), Some(sample()));
    }
}
