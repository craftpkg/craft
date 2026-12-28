use std::fmt::Display;
use std::path::PathBuf;

use contract::Context;
use network::Integrity;
use package::{PackageJson, PlatformConstraints};
use sha2::{Digest, Sha256};

use crate::NodeId;

/// Hex characters of the source hash used in store entry names.
const SOURCE_HASH_LENGTH: usize = 12;

#[derive(Debug, Clone)]
pub struct ResolvedArtifact {
    pub name: String,
    pub version: String,
    pub source: ArtifactSource,
    pub integrity: Option<Integrity>,
    pub package: Option<PackageJson>,
    /// The `os` / `cpu` / `libc` the package is limited to.
    pub platform: PlatformConstraints,
}

/// Where a package's files come from.
#[derive(Debug, Clone, PartialEq)]
pub enum ArtifactSource {
    Registry {
        tarball_url: String,
    },
    /// A tarball URL dependency, extracted into the store by its content hash.
    Tarball {
        url: String,
    },
    /// A `file:` tarball, extracted into the store by its content hash.
    LocalTarball {
        path: PathBuf,
    },
    /// A `file:` directory, copied from its source into the project on every install.
    Directory {
        path: PathBuf,
    },
    /// A `link:` directory, symlinked in place with none of its dependencies installed.
    Link {
        path: PathBuf,
    },
    /// A git repository pinned to a commit, stored by repository and commit.
    Git {
        url: String,
        sha: String,
    },
}

impl ResolvedArtifact {
    pub fn to_cache_key(&self) -> String {
        format!("{}-{}", self.name, self.version)
    }

    /// Registry versions are identified by version; every other source by where it came from,
    /// since two local copies or URLs can share a version and still differ.
    pub fn node_id(&self) -> NodeId {
        let location = self.location();
        NodeId::new(&self.name, location.as_deref().unwrap_or(&self.version))
    }

    /// The dependency spec that asks for exactly this package.
    pub fn exact_spec(&self) -> String {
        self.location()
            .unwrap_or_else(|| format!("npm:{}@{}", self.name, self.version))
    }

    /// How messages tell it apart from others that a dependency called `name` could be: by its
    /// version if it is the registry package of that name, else by its id.
    pub fn label_for(&self, name: &str) -> String {
        let is_from_registry = self.location().is_none();
        let is_namesake = is_from_registry && self.name == name;
        if is_namesake {
            self.version.clone()
        } else {
            self.node_id().to_string()
        }
    }

    /// Where a package that isn't from a registry came from.
    fn location(&self) -> Option<String> {
        match &self.source {
            ArtifactSource::Registry { .. } => None,
            ArtifactSource::Tarball { url } => Some(url.clone()),
            ArtifactSource::LocalTarball { path } | ArtifactSource::Directory { path } => {
                Some(format!("file:{}", path.display()))
            }
            ArtifactSource::Link { path } => Some(format!("link:{}", path.display())),
            ArtifactSource::Git { url, sha } => Some(format!("git+{url}#{sha}")),
        }
    }

    /// The directory holding the package's files: its store entry, or the local directory for
    /// `file:` and `link:` dependencies.
    /// Registry entries are named `<name>@<version>-<hash>` so the store stays readable, with
    /// the hash of the integrity keeping same-named versions from different registries apart.
    pub fn package_dir(&self, context: &Context) -> PathBuf {
        match &self.source {
            ArtifactSource::Registry { tarball_url } => {
                let key = self
                    .integrity
                    .as_ref()
                    .map_or_else(|| tarball_url.clone(), Integrity::to_string);
                let release = path_segment(&format!("{}@{}", self.name, self.version));
                context
                    .store_dir()
                    .join(format!("{release}-{}", short_hash(&key)))
            }
            ArtifactSource::Link { path } | ArtifactSource::Directory { path } => path.clone(),
            ArtifactSource::Tarball { .. } | ArtifactSource::LocalTarball { .. } => {
                let key = self
                    .integrity
                    .as_ref()
                    .map_or_else(|| self.node_id().to_string(), Integrity::to_string);
                store_entry(context, "tarball", &key)
            }
            ArtifactSource::Git { url, sha } => git_package_dir(context, url, sha),
        }
    }
}

impl Display for ResolvedArtifact {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}", self.name, self.version)
    }
}

/// A short, stable hash of `key` for directory names in the store and virtual store.
pub fn short_hash(key: &str) -> String {
    full_hash(key)[..SOURCE_HASH_LENGTH].to_string()
}

/// The hash of `key` in 64 hex characters, for names that vouch for what they hold: two keys with
/// the same [`short_hash`] can be made on purpose.
pub fn full_hash(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `text` as the name of a single file or directory: `@scope/x` becomes `@scope+x`.
pub fn path_segment(text: &str) -> String {
    text.chars()
        .map(|character| match character {
            '/' | '\\' => '+',
            ':' if cfg!(windows) => '+',
            other => other,
        })
        .collect()
}

pub(crate) fn git_package_dir(context: &Context, url: &str, sha: &str) -> PathBuf {
    store_entry(context, "git", &format!("{url}#{sha}"))
}

/// Named by source rather than package, since a tarball's name is only known once extracted.
pub(crate) fn store_entry(context: &Context, kind: &str, key: &str) -> PathBuf {
    context
        .store_dir()
        .join(format!("{kind}-{}", full_hash(key)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn artifact(source: ArtifactSource) -> ResolvedArtifact {
        ResolvedArtifact {
            name: "local-lib".to_string(),
            version: "0.1.0".to_string(),
            source,
            integrity: None,
            platform: Default::default(),
            package: None,
        }
    }

    #[test]
    fn test_registry_packages_stay_directly_in_the_store() {
        let context = Context::new("/work/app".into(), "/home/me/.craft".into(), false);
        let entry = |name: &str, version: &str| {
            let artifact = ResolvedArtifact {
                name: name.to_string(),
                version: version.to_string(),
                source: ArtifactSource::Registry {
                    tarball_url: "https://registry.test/x.tgz".to_string(),
                },
                integrity: None,
                package: None,
                platform: PlatformConstraints::default(),
            };
            let dir = artifact.package_dir(&context);
            assert_eq!(dir.parent(), Some(context.store_dir().as_path()), "{dir:?}");
            dir.file_name().unwrap().to_string_lossy().into_owned()
        };

        assert!(entry("@types/node", "1.0.0-rc.1+b").starts_with("@types+node@1.0.0-rc.1+b-"));
        entry("evil", "1.0.0/../../../../outside");
        entry("evil", "1.0.0\\..\\outside");
        entry("../../evil", "1.0.0");
    }

    #[test]
    fn test_tarball_and_git_entries_are_named_by_the_whole_hash() {
        let context = Context::new("/work/app".into(), "/home/me/.craft".into(), false);
        let tarball = ResolvedArtifact {
            integrity: Some(Integrity::sha512_of(b"ms")),
            ..artifact(ArtifactSource::Tarball {
                url: "https://x.test/ms.tgz".to_string(),
            })
        };
        let git = artifact(ArtifactSource::Git {
            url: "https://x.test/ms.git".to_string(),
            sha: "abc123".to_string(),
        });

        for (artifact, kind) in [(tarball, "tarball-"), (git, "git-")] {
            let dir = artifact.package_dir(&context);
            let name = dir.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with(kind), "{name}");
            assert_eq!(name.len(), kind.len() + 64, "{name}");
        }
    }

    #[test]
    fn test_node_ids_name_the_source() {
        let registry = artifact(ArtifactSource::Registry {
            tarball_url: String::new(),
        });
        let directory = artifact(ArtifactSource::Directory {
            path: "/app/libs/local-lib".into(),
        });
        let link = artifact(ArtifactSource::Link {
            path: "/app/libs/local-lib".into(),
        });

        assert_eq!(registry.node_id().to_string(), "local-lib@0.1.0");
        assert_eq!(
            directory.node_id().to_string(),
            "local-lib@file:/app/libs/local-lib"
        );
        assert_eq!(
            link.node_id().to_string(),
            "local-lib@link:/app/libs/local-lib"
        );
    }

    #[test]
    fn test_exact_specs_and_labels_tell_packages_apart() {
        let cases = [
            (
                ArtifactSource::Registry {
                    tarball_url: String::new(),
                },
                "npm:local-lib@0.1.0",
                "0.1.0",
            ),
            (
                ArtifactSource::Git {
                    url: "https://x.test/lib.git".to_string(),
                    sha: "abc123".to_string(),
                },
                "git+https://x.test/lib.git#abc123",
                "local-lib@git+https://x.test/lib.git#abc123",
            ),
            (
                ArtifactSource::Tarball {
                    url: "https://x.test/lib.tgz".to_string(),
                },
                "https://x.test/lib.tgz",
                "local-lib@https://x.test/lib.tgz",
            ),
            (
                ArtifactSource::Link {
                    path: "/app/lib".into(),
                },
                "link:/app/lib",
                "local-lib@link:/app/lib",
            ),
        ];
        for (source, spec, label) in cases {
            let artifact = artifact(source);
            assert_eq!(artifact.exact_spec(), spec);
            assert_eq!(artifact.label_for("local-lib"), label);
        }

        let registry = artifact(ArtifactSource::Registry {
            tarball_url: String::new(),
        });
        assert_eq!(registry.label_for("alias"), "local-lib@0.1.0");
    }

    #[test]
    fn test_package_dirs() {
        let context = Context::new("/app".into(), "/home/me/.craft".into(), false);
        let link = artifact(ArtifactSource::Link {
            path: "/app/libs/local-lib".into(),
        });
        let directory = artifact(ArtifactSource::Directory {
            path: "/app/libs/local-lib".into(),
        });
        let other_directory = artifact(ArtifactSource::Directory {
            path: "/other/libs/local-lib".into(),
        });

        assert_eq!(
            link.package_dir(&context),
            PathBuf::from("/app/libs/local-lib")
        );
        assert_eq!(
            directory.package_dir(&context),
            PathBuf::from("/app/libs/local-lib")
        );
        assert_ne!(
            directory.package_dir(&context),
            other_directory.package_dir(&context)
        );

        let registry = ResolvedArtifact {
            name: "@types/node".to_string(),
            version: "22.20.5".to_string(),
            source: ArtifactSource::Registry {
                tarball_url: "https://registry.test/node.tgz".to_string(),
            },
            integrity: Some(Integrity::sha512_of(b"node")),
            package: None,
            platform: PlatformConstraints::default(),
        };
        let entry = registry.package_dir(&context);
        let entry_name = entry.file_name().unwrap().to_string_lossy();
        assert_eq!(
            entry.parent().unwrap(),
            Path::new("/home/me/.craft/store/v1")
        );
        assert!(entry_name.starts_with("@types+node@22.20.5-"));
        assert_eq!(
            entry_name.len(),
            "@types+node@22.20.5-".len() + SOURCE_HASH_LENGTH
        );
    }
}
