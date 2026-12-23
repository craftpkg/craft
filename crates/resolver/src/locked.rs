use std::collections::{BTreeSet, HashMap, HashSet};

use lockfile::{LockedPackage, LockedSource, Lockfile};
use network::Integrity;
use node_semver::Version;
use package::{LockUse, PlatformConstraints, VersionRequirement};

use crate::git::GitSpec;
use crate::{ArtifactSource, ResolvedArtifact};

/// What `craft.lock` already decided, consulted before the registry or a git remote so an
/// unchanged project resolves without metadata requests.
#[derive(Debug, Default)]
pub struct LockPreferences {
    registry: HashMap<String, Vec<LockedVersion>>,
    git_commits: HashMap<String, String>,
    /// Every locked package a request can be pinned to, by its craft.lock key.
    pins: HashMap<String, Pin>,
}

#[derive(Debug)]
enum Pin {
    Registry(LockedVersion),
    Git { url: String, commit: String },
}

#[derive(Debug, Clone)]
struct LockedVersion {
    name: String,
    version: Version,
    tarball: String,
    integrity: Option<String>,
    platform: PlatformConstraints,
}

impl LockPreferences {
    /// `refreshed` packages answer only requests pinned to them. One package can have several
    /// keys, one per set of peers, so refreshing any of them refreshes the package.
    pub fn from_lockfile(lockfile: &Lockfile, refreshed: &BTreeSet<String>) -> Self {
        let refreshed_releases: HashSet<_> = refreshed
            .iter()
            .filter_map(|key| lockfile.packages.get(key))
            .map(release)
            .collect();

        let mut preferences = Self::default();
        for (key, package) in &lockfile.packages {
            let Some(pin) = Pin::from_locked(package) else {
                continue;
            };
            let is_refreshed = refreshed_releases.contains(&release(package));
            if !is_refreshed {
                preferences.prefer(&pin);
            }
            preferences.pins.insert(key.clone(), pin);
        }
        preferences
    }

    fn prefer(&mut self, pin: &Pin) {
        match pin {
            Pin::Registry(locked) => {
                let versions = self.registry.entry(locked.name.clone()).or_default();
                let is_listed = versions
                    .iter()
                    .any(|listed| listed.version == locked.version);
                if !is_listed {
                    versions.push(locked.clone());
                }
            }
            Pin::Git { url, commit } => {
                self.git_commits.insert(url.clone(), commit.clone());
            }
        }
    }

    /// The locked version `lock_use` allows for a registry request.
    pub fn registry(
        &self,
        lock_use: &LockUse,
        name: &str,
        requirement: &VersionRequirement,
    ) -> Option<ResolvedArtifact> {
        let locked = match lock_use {
            LockUse::Fresh => None,
            LockUse::Preferred => self.highest(name, requirement),
            LockUse::Pinned(key) => match self.pins.get(key)? {
                Pin::Registry(locked) => Some(locked),
                Pin::Git { .. } => None,
            },
        };
        locked.map(LockedVersion::artifact)
    }

    /// The locked commit `lock_use` allows for a git dependency spec, matched by the URL it
    /// clones.
    pub fn git_commit(&self, lock_use: &LockUse, spec: &str) -> Option<&str> {
        let clone_url = GitSpec::parse(spec)?.clone_url;
        match lock_use {
            LockUse::Fresh => None,
            LockUse::Preferred => self.git_commits.get(&clone_url).map(String::as_str),
            LockUse::Pinned(key) => match self.pins.get(key)? {
                Pin::Git { url, commit } if *url == clone_url => Some(commit),
                _ => None,
            },
        }
    }

    /// The highest locked version of `name` that satisfies `requirement`; for a dist-tag, the
    /// highest locked version at all, since the lockfile pins what the tag meant when locked.
    fn highest(&self, name: &str, requirement: &VersionRequirement) -> Option<&LockedVersion> {
        self.registry
            .get(name)?
            .iter()
            .filter(|locked| match requirement {
                VersionRequirement::Exact(version) => locked.version == *version,
                VersionRequirement::Range(range) => range.satisfies(&locked.version),
                VersionRequirement::Tag(_) => true,
            })
            .max_by(|a, b| a.version.cmp(&b.version))
    }
}

impl Pin {
    /// `None` for sources that are always read from where they are, such as `file:` paths.
    fn from_locked(package: &LockedPackage) -> Option<Self> {
        match &package.resolution {
            LockedSource::Registry { tarball, integrity } => Some(Self::Registry(LockedVersion {
                name: package.name.clone(),
                version: Version::parse(&package.version).ok()?,
                tarball: tarball.clone(),
                integrity: integrity.clone(),
                platform: PlatformConstraints {
                    os: package.os.clone(),
                    cpu: package.cpu.clone(),
                    libc: package.libc.clone(),
                },
            })),
            LockedSource::Git { url, commit } => Some(Self::Git {
                url: url.clone(),
                commit: commit.clone(),
            }),
            _ => None,
        }
    }
}

impl LockedVersion {
    fn artifact(&self) -> ResolvedArtifact {
        ResolvedArtifact {
            name: self.name.clone(),
            version: self.version.to_string(),
            source: ArtifactSource::Registry {
                tarball_url: self.tarball.clone(),
            },
            integrity: self
                .integrity
                .as_deref()
                .and_then(|integrity| Integrity::parse(integrity).ok()),
            package: None,
            platform: self.platform.clone(),
        }
    }
}

/// What a locked package is regardless of the peers it was resolved with.
fn release(package: &LockedPackage) -> (&str, &str, &LockedSource) {
    (&package.name, &package.version, &package.resolution)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry_package(name: &str, version: &str) -> LockedPackage {
        LockedPackage::new(
            name,
            version,
            LockedSource::Registry {
                tarball: format!("https://registry.test/{name}-{version}.tgz"),
                integrity: None,
            },
        )
    }

    fn preferences() -> LockPreferences {
        LockPreferences::from_lockfile(&lockfile(), &BTreeSet::new())
    }

    fn lockfile() -> Lockfile {
        let mut lockfile = Lockfile::default();
        for (key, package) in [
            ("react@18.3.1", registry_package("react", "18.3.1")),
            ("react@19.2.0", registry_package("react", "19.2.0")),
            ("react@19.2.0_x@1.0.0", registry_package("react", "19.2.0")),
        ] {
            lockfile.packages.insert(key.to_string(), package);
        }
        lockfile.packages.insert(
            "lib@git".to_string(),
            LockedPackage {
                resolution: LockedSource::Git {
                    url: "https://github.com/o/lib.git".to_string(),
                    commit: "abc123".to_string(),
                },
                ..registry_package("lib", "1.0.0")
            },
        );
        lockfile
    }

    fn requirement(spec: &str) -> VersionRequirement {
        package::DependencySpec::parse("react", Some(spec))
            .unwrap()
            .registry_target()
            .unwrap()
            .1
            .clone()
    }

    fn locked_version(spec: &str) -> Option<String> {
        version(&preferences(), &LockUse::Preferred, spec)
    }

    fn version(preferences: &LockPreferences, lock_use: &LockUse, spec: &str) -> Option<String> {
        preferences
            .registry(lock_use, "react", &requirement(spec))
            .map(|artifact| artifact.version)
    }

    fn pinned(key: &str) -> LockUse {
        LockUse::Pinned(key.to_string())
    }

    #[test]
    fn test_prefers_the_highest_locked_version_in_range() {
        assert_eq!(locked_version("^18.0.0"), Some("18.3.1".to_string()));
        assert_eq!(locked_version(">=18"), Some("19.2.0".to_string()));
        assert_eq!(locked_version("19.2.0"), Some("19.2.0".to_string()));
        assert_eq!(locked_version("latest"), Some("19.2.0".to_string()));
        assert_eq!(locked_version("^20.0.0"), None);
        assert!(
            preferences()
                .registry(&LockUse::Preferred, "vue", &requirement("*"))
                .is_none()
        );
    }

    #[test]
    fn test_pins_answer_with_exactly_their_package() {
        let preferences = preferences();
        let version = |lock_use: &LockUse| version(&preferences, lock_use, ">=18");

        assert_eq!(version(&pinned("react@18.3.1")), Some("18.3.1".to_string()));
        assert_eq!(
            version(&pinned("react@19.2.0_x@1.0.0")),
            Some("19.2.0".to_string())
        );
        assert_eq!(version(&pinned("react@17.0.0")), None);
        assert_eq!(version(&pinned("lib@git")), None);
        assert_eq!(version(&LockUse::Fresh), None);
    }

    #[test]
    fn test_refreshed_packages_only_answer_pins() {
        let refreshed = BTreeSet::from(["react@19.2.0".to_string(), "lib@git".to_string()]);
        let preferences = LockPreferences::from_lockfile(&lockfile(), &refreshed);

        assert_eq!(
            version(&preferences, &LockUse::Preferred, ">=18"),
            Some("18.3.1".to_string())
        );
        assert_eq!(
            version(&preferences, &pinned("react@19.2.0"), ">=18"),
            Some("19.2.0".to_string())
        );
        let url = "git+https://github.com/o/lib.git";
        assert_eq!(preferences.git_commit(&LockUse::Preferred, url), None);
        assert_eq!(
            preferences.git_commit(&pinned("lib@git"), url),
            Some("abc123")
        );
    }

    #[test]
    fn test_locked_artifacts_point_at_the_locked_tarball() {
        let artifact = preferences()
            .registry(&LockUse::Preferred, "react", &requirement("^18"))
            .unwrap();
        assert_eq!(
            artifact.source,
            ArtifactSource::Registry {
                tarball_url: "https://registry.test/react-18.3.1.tgz".to_string()
            }
        );
        assert!(artifact.package.is_none());
    }

    #[test]
    fn test_remembers_git_commits_by_url() {
        let preferences = preferences();
        let commit = |lock_use: &LockUse, spec: &str| {
            let commit = preferences.git_commit(lock_use, spec);
            commit.map(str::to_string)
        };

        for lock_use in [LockUse::Preferred, pinned("lib@git")] {
            assert_eq!(
                commit(&lock_use, "github:o/lib"),
                Some("abc123".to_string())
            );
            assert_eq!(commit(&lock_use, "github:o/other"), None);
        }
        assert_eq!(commit(&LockUse::Fresh, "github:o/lib"), None);
        assert_eq!(commit(&pinned("react@18.3.1"), "github:o/lib"), None);
    }
}
