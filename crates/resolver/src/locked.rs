use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use lockfile::{LockedPackage, LockedSource, Lockfile};
use network::Integrity;
use node_semver::Version;
use package::{DependencySpec, LockUse, PlatformConstraints, VersionRequirement};

use crate::git::GitSpec;
use crate::unprovided_peers::unprovided_peers;
use crate::{ArtifactSource, NodeId, ResolvedArtifact};

/// What `craft.lock` already decided, consulted before the registry or a git remote so an
/// unchanged project resolves without metadata requests.
#[derive(Debug, Default)]
pub struct LockPreferences {
    registry: HashMap<String, Vec<LockedVersion>>,
    git_commits: HashMap<String, String>,
    /// Every locked package a request can be pinned to, by its craft.lock key.
    pins: HashMap<String, Pin>,
    /// What each locked package that isn't refreshed resolved its own dependencies to.
    recorded: HashMap<Release, RecordedDependencies>,
    /// Every locked package, whatever the source, by its craft.lock key.
    packages: HashMap<String, ResolvedArtifact>,
    /// What each tarball that isn't refreshed must contain, by its [`address`].
    tarballs: HashMap<LockedSource, TarballAnswer>,
    /// Where craft.lock has each locked `file:` package, by its craft.lock key.
    local_sources: HashMap<String, LockedSource>,
}

/// What craft.lock says about the contents of a tarball dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockedTarball {
    /// It isn't locked, or craft.lock may not answer for it.
    Unlocked,
    WithoutHash,
    Hash(Integrity),
    /// The file with this hash if it is at hand, else whatever the server has.
    HashOrNew(Integrity),
}

/// Why craft.lock can't say what a tarball must contain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokenHash {
    /// Its entries for one address have different hashes.
    Different,
    /// The hash as craft.lock has it.
    Unreadable(String),
}

type TarballAnswer = Result<LockedTarball, BrokenHash>;

/// What craft.lock says a package's dependencies resolved to, by name, as craft.lock keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordedDependencies {
    /// Optional ones included.
    pub dependencies: BTreeMap<String, String>,
    /// Only those that nobody provided, which the package brought itself. Usually one key each;
    /// otherwise the highest version first, after keys without an entry.
    pub peers: BTreeMap<String, Vec<String>>,
}

/// A package at one version and source, regardless of its peers. The id alone lacks the version of
/// a local folder.
pub type Release = (NodeId, String);

/// A [`Release`] as craft.lock spells it: name, version and source.
pub(crate) type LockedRelease<'l> = (&'l str, &'l str, &'l LockedSource);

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
    /// `refreshed` packages answer only requests that name their key, and their own recorded
    /// dependencies are ignored. One package can have several keys, one per set of peers, so
    /// refreshing any of them refreshes the package. `installed` is the part of `lockfile` that is
    /// being installed, which decides the peers nobody provides. `root` is the directory craft.lock
    /// is in.
    pub fn from_lockfile(
        lockfile: &Lockfile,
        installed: &Lockfile,
        refreshed: &BTreeSet<String>,
        root: &Path,
    ) -> Self {
        let refreshed_releases: HashSet<_> = refreshed
            .iter()
            .filter_map(|key| lockfile.packages.get(key))
            .map(release)
            .collect();

        let unprovided_peers = unprovided_peers(installed);
        let mut preferences = Self::default();
        for (key, package) in &lockfile.packages {
            let artifact = locked_artifact(package, root);
            let is_refreshed = refreshed_releases.contains(&release(package));
            if !is_refreshed {
                let peers = unprovided_peers.get(&release(package));
                preferences.record(own_release(&artifact), package, peers);
            }
            if is_local(&artifact.source) {
                let source = package.resolution.clone();
                preferences.local_sources.insert(key.clone(), source);
            }
            preferences.packages.insert(key.clone(), artifact);
            let Some(pin) = Pin::from_locked(package) else {
                continue;
            };
            if !is_refreshed {
                preferences.prefer(&pin);
            }
            preferences.pins.insert(key.clone(), pin);
        }
        preferences.lock_tarballs(lockfile);
        for key in refreshed {
            if let Some(package) = lockfile.packages.get(key) {
                preferences.unlock_tarball(&package.resolution);
            }
        }
        preferences
    }

    /// Accepts any contents for `source`, whichever package depends on it: they all share the one
    /// hash craft.lock has for it.
    pub fn unlock_tarball(&mut self, source: &LockedSource) {
        self.tarballs.remove(&address(source));
    }

    /// Accepts new contents for every tarball that is still locked, but only where the locked ones
    /// would have to be downloaded.
    pub fn accept_new_tarballs(&mut self) {
        self.tarballs.retain(|_, locked| locked.is_ok());
        for locked in self.tarballs.values_mut() {
            if let Ok(LockedTarball::Hash(hash)) = locked {
                *locked = Ok(LockedTarball::HashOrNew(hash.clone()));
            }
        }
    }

    fn lock_tarballs(&mut self, lockfile: &Lockfile) {
        for package in lockfile.packages.values() {
            let Some(locked) = locked_tarball(&package.resolution) else {
                continue;
            };
            let known = self
                .tarballs
                .entry(address(&package.resolution))
                .or_insert(Ok(LockedTarball::WithoutHash));
            let adds_nothing = locked == Ok(LockedTarball::WithoutHash) || locked == *known;
            if adds_nothing {
                continue;
            }
            *known = match known {
                Ok(LockedTarball::WithoutHash) => locked,
                _ => Err(BrokenHash::Different),
            };
        }
    }

    /// Keys that differ only in peers record the same dependencies, so the first one stands for all.
    fn record(
        &mut self,
        release: Release,
        package: &LockedPackage,
        peers: Option<&BTreeMap<&str, Vec<&str>>>,
    ) {
        self.recorded
            .entry(release)
            .or_insert_with(|| RecordedDependencies {
                dependencies: package
                    .dependencies
                    .iter()
                    .chain(&package.optional_dependencies)
                    .map(|(name, key)| (name.clone(), key.clone()))
                    .collect(),
                peers: peers
                    .into_iter()
                    .flatten()
                    .map(|(name, keys)| {
                        let keys = keys.iter().map(ToString::to_string).collect();
                        (name.to_string(), keys)
                    })
                    .collect(),
            });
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

    /// What craft.lock has `artifact`, requested with `lock_use`, as: usually itself. A `file:`
    /// package can be at another path on each machine, as with `~/lib` or inside another package,
    /// so one that isn't locked at its path is the package `lock_use` names, if they are alike.
    pub fn locked_release(&self, artifact: &ResolvedArtifact, lock_use: &LockUse) -> Release {
        let own = own_release(artifact);
        let is_found = !is_local(&artifact.source) || self.recorded.contains_key(&own);
        if is_found {
            return own;
        }
        let (LockUse::Pinned(key) | LockUse::Recorded(key)) = lock_use else {
            return own;
        };
        self.packages
            .get(key)
            .filter(|locked| is_same_apart_from_path(locked, artifact))
            .map(own_release)
            .filter(|elsewhere| self.recorded.contains_key(elsewhere))
            .unwrap_or(own)
    }

    /// `None` when craft.lock lacks the package or it is being refreshed.
    pub fn recorded_dependencies(&self, release: &Release) -> Option<&RecordedDependencies> {
        self.recorded.get(release)
    }

    /// Whether `lock_use` names a recorded package that has no entry of its own, as after merging
    /// craft.lock by hand.
    pub fn has_lost(&self, lock_use: &LockUse) -> bool {
        matches!(lock_use, LockUse::Recorded(key) if !self.packages.contains_key(key))
    }

    /// The distinct packages under `keys`, which are in descending order, lowest version first, as
    /// messages name them for the dependency `name`.
    pub fn labels_of(&self, keys: &[String], name: &str) -> Vec<String> {
        let mut labels = Vec::new();
        for artifact in keys.iter().rev().filter_map(|key| self.packages.get(key)) {
            let label = artifact.label_for(name);
            if !labels.contains(&label) {
                labels.push(label);
            }
        }
        labels
    }

    /// The dependency spec that asks for exactly the locked package under `key`.
    pub fn exact_spec(&self, key: &str) -> Option<String> {
        self.packages.get(key).map(ResolvedArtifact::exact_spec)
    }

    /// Whether the locked package under `key` is what `spec` asks for.
    pub fn fits(&self, key: &str, spec: &DependencySpec) -> bool {
        match spec {
            DependencySpec::Registry { name, requirement }
            | DependencySpec::Alias {
                name, requirement, ..
            } => self.recorded_version(key, name, requirement).is_some(),
            DependencySpec::Git { url, .. } => GitSpec::parse(url)
                .is_some_and(|git| self.pinned_commit(key, &git.clone_url).is_some()),
            _ => false,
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
            LockUse::Recorded(key) => self
                .recorded_version(key, name, requirement)
                .or_else(|| self.highest(name, requirement)),
        };
        locked.map(LockedVersion::artifact)
    }

    /// The locked commit `lock_use` allows for a git dependency spec, matched by the URL it
    /// clones.
    pub fn git_commit(&self, lock_use: &LockUse, spec: &str) -> Option<&str> {
        let clone_url = GitSpec::parse(spec)?.clone_url;
        match lock_use {
            LockUse::Fresh => None,
            LockUse::Preferred => self.preferred_commit(&clone_url),
            LockUse::Pinned(key) => self.pinned_commit(key, &clone_url),
            LockUse::Recorded(key) => self
                .pinned_commit(key, &clone_url)
                .or_else(|| self.preferred_commit(&clone_url)),
        }
    }

    /// What `lock_use` requires of the contents of the tarball at `source`, whose own hash is
    /// ignored.
    pub fn tarball(&self, lock_use: &LockUse, source: &LockedSource) -> TarballAnswer {
        if *lock_use == LockUse::Fresh {
            return Ok(LockedTarball::Unlocked);
        }
        self.tarballs
            .get(&address(source))
            .cloned()
            .unwrap_or(Ok(LockedTarball::Unlocked))
    }

    /// [`Self::tarball`] for the local one at `path`, relative to the directory craft.lock is in.
    /// Paths such as `~/ms.tgz`, or inside another package, are different ones on each machine, so
    /// one that isn't locked is compared with the package `lock_use` names.
    pub fn local_tarball(&self, lock_use: &LockUse, path: &str) -> TarballAnswer {
        let source = LockedSource::LocalTarball {
            path: path.to_string(),
            integrity: None,
        };
        let locked = self.tarball(lock_use, &source)?;
        let (LockedTarball::Unlocked, LockUse::Pinned(key) | LockUse::Recorded(key)) =
            (&locked, lock_use)
        else {
            return Ok(locked);
        };
        match self.local_sources.get(key) {
            Some(elsewhere) => self.tarball(lock_use, elsewhere),
            None => Ok(locked),
        }
    }

    fn preferred_commit(&self, clone_url: &str) -> Option<&str> {
        self.git_commits.get(clone_url).map(String::as_str)
    }

    fn pinned_commit(&self, key: &str, clone_url: &str) -> Option<&str> {
        match self.pins.get(key)? {
            Pin::Git { url, commit } if url == clone_url => Some(commit),
            _ => None,
        }
    }

    fn recorded_version(
        &self,
        key: &str,
        name: &str,
        requirement: &VersionRequirement,
    ) -> Option<&LockedVersion> {
        let Pin::Registry(locked) = self.pins.get(key)? else {
            return None;
        };
        let fits = locked.name == name && accepts(requirement, &locked.version);
        fits.then_some(locked)
    }

    /// The highest locked version of `name` that satisfies `requirement`.
    fn highest(&self, name: &str, requirement: &VersionRequirement) -> Option<&LockedVersion> {
        self.registry
            .get(name)?
            .iter()
            .filter(|locked| accepts(requirement, &locked.version))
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
pub(crate) fn release(package: &LockedPackage) -> LockedRelease<'_> {
    (&package.name, &package.version, &package.resolution)
}

/// `None` for sources that aren't tarball dependencies.
fn locked_tarball(source: &LockedSource) -> Option<TarballAnswer> {
    let (LockedSource::Tarball { integrity, .. } | LockedSource::LocalTarball { integrity, .. }) =
        source
    else {
        return None;
    };
    let Some(integrity) = integrity else {
        return Some(Ok(LockedTarball::WithoutHash));
    };
    let hash = Integrity::parse(integrity)
        .map(LockedTarball::Hash)
        .map_err(|_| BrokenHash::Unreadable(integrity.clone()));
    Some(hash)
}

/// Where a tarball dependency is, regardless of its contents.
fn address(source: &LockedSource) -> LockedSource {
    let mut address = source.clone();
    if let LockedSource::Tarball { integrity, .. } | LockedSource::LocalTarball { integrity, .. } =
        &mut address
    {
        *integrity = None;
    }
    address
}

/// An artifact as itself, wherever craft.lock has it.
fn own_release(artifact: &ResolvedArtifact) -> Release {
    (artifact.node_id(), artifact.version.clone())
}

/// Whether the source is a `file:` path.
fn is_local(source: &ArtifactSource) -> bool {
    matches!(
        source,
        ArtifactSource::LocalTarball { .. } | ArtifactSource::Directory { .. }
    )
}

fn is_same_apart_from_path(locked: &ResolvedArtifact, artifact: &ResolvedArtifact) -> bool {
    let is_same_kind =
        std::mem::discriminant(&locked.source) == std::mem::discriminant(&artifact.source);
    is_same_kind && locked.name == artifact.name && locked.version == artifact.version
}

/// The package as an install resolves it, its local paths absolute again.
fn locked_artifact(package: &LockedPackage, root: &Path) -> ResolvedArtifact {
    let absolute = |path: &str| fsutil::normalize_lexically(&root.join(path));
    let source = match &package.resolution {
        LockedSource::Registry { tarball, .. } => ArtifactSource::Registry {
            tarball_url: tarball.clone(),
        },
        LockedSource::Tarball { url, .. } => ArtifactSource::Tarball { url: url.clone() },
        LockedSource::LocalTarball { path, .. } => ArtifactSource::LocalTarball {
            path: absolute(path),
        },
        LockedSource::Directory { path } => ArtifactSource::Directory {
            path: absolute(path),
        },
        LockedSource::Link { path } => ArtifactSource::Link {
            path: absolute(path),
        },
        LockedSource::Git { url, commit } => ArtifactSource::Git {
            url: url.clone(),
            sha: commit.clone(),
        },
    };
    ResolvedArtifact {
        name: package.name.clone(),
        version: package.version.clone(),
        source,
        integrity: None,
        package: None,
        platform: PlatformConstraints::default(),
    }
}

/// A dist-tag accepts any version, since the lockfile pins what the tag meant when locked.
fn accepts(requirement: &VersionRequirement, version: &Version) -> bool {
    match requirement {
        VersionRequirement::Exact(exact) => version == exact,
        VersionRequirement::Range(range) => range.satisfies(version),
        VersionRequirement::Tag(_) => true,
    }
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
        LockPreferences::from_lockfile(
            &lockfile(),
            &lockfile(),
            &BTreeSet::new(),
            Path::new("/work/app"),
        )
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

    fn recorded(key: &str) -> LockUse {
        LockUse::Recorded(key.to_string())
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
    fn test_recorded_versions_fall_back_when_they_no_longer_fit() {
        let preferences = preferences();
        let version = |key: &str, spec: &str| version(&preferences, &recorded(key), spec);

        assert_eq!(version("react@18.3.1", ">=18"), Some("18.3.1".to_string()));
        assert_eq!(
            version("react@18.3.1", "latest"),
            Some("18.3.1".to_string())
        );
        assert_eq!(version("react@18.3.1", "^19"), Some("19.2.0".to_string()));
        assert_eq!(version("lib@git", ">=18"), Some("19.2.0".to_string()));
        assert_eq!(version("react@18.3.1", "^20"), None);
    }

    #[test]
    fn test_recorded_commits_are_told_apart_by_key() {
        let mut lockfile = lockfile();
        let mut other = lockfile.packages["lib@git"].clone();
        other.resolution = LockedSource::Git {
            url: "https://github.com/o/lib.git".to_string(),
            commit: "def456".to_string(),
        };
        lockfile.packages.insert("lib@git2".to_string(), other);
        let preferences = LockPreferences::from_lockfile(
            &lockfile,
            &lockfile,
            &BTreeSet::new(),
            Path::new("/work/app"),
        );
        let commit = |key: &str| preferences.git_commit(&recorded(key), "github:o/lib");

        assert_eq!(commit("lib@git"), Some("abc123"));
        assert_eq!(commit("lib@git2"), Some("def456"));
        assert_eq!(commit("react@18.3.1"), Some("def456"));
    }

    #[test]
    fn test_records_the_dependencies_of_local_packages_by_their_path() {
        let source = LockedSource::Directory {
            path: "../shared/lib".to_string(),
        };
        let mut lib = LockedPackage::new("lib", "1.0.0", source);
        lib.dependencies
            .insert("react".to_string(), "react@18.3.1".to_string());
        lib.optional_dependencies
            .insert("vue".to_string(), "vue@3.0.0".to_string());
        let key = "lib@file:../shared/lib";
        let mut lockfile = lockfile();
        lockfile.packages.insert(key.to_string(), lib);
        let artifact = |version: &str, dir: &str| ResolvedArtifact {
            name: "lib".to_string(),
            version: version.to_string(),
            source: ArtifactSource::Directory {
                path: fsutil::normalize_lexically(Path::new(dir)),
            },
            integrity: None,
            package: None,
            platform: PlatformConstraints::default(),
        };
        let recorded = |refreshed: &[&str], version: &str, dir: &str| {
            let refreshed = refreshed.iter().map(ToString::to_string).collect();
            LockPreferences::from_lockfile(&lockfile, &lockfile, &refreshed, Path::new("/work/app"))
                .recorded_dependencies(&own_release(&artifact(version, dir)))
                .cloned()
        };

        assert_eq!(
            recorded(&[], "1.0.0", "/work/shared/lib"),
            Some(RecordedDependencies {
                dependencies: BTreeMap::from([
                    ("react".to_string(), "react@18.3.1".to_string()),
                    ("vue".to_string(), "vue@3.0.0".to_string()),
                ]),
                peers: BTreeMap::new(),
            })
        );
        assert_eq!(recorded(&[], "1.1.0", "/work/shared/lib"), None);
        assert_eq!(recorded(&[], "1.0.0", "/work/app/lib"), None);
        assert_eq!(recorded(&[key], "1.0.0", "/work/shared/lib"), None);
    }

    #[test]
    fn test_a_moved_local_package_is_the_one_its_request_names() {
        let mut lockfile = lockfile();
        for (key, version, path) in [
            ("lib@home", "1.0.0", "../../home/me/lib"),
            ("lib@vendor", "1.0.0", "vendor/lib"),
            ("lib@old", "0.9.0", "../../home/me/old"),
        ] {
            let source = LockedSource::Directory {
                path: path.to_string(),
            };
            let package = LockedPackage::new("lib", version, source);
            lockfile.packages.insert(key.to_string(), package);
        }
        let at = |path: &str| fsutil::normalize_lexically(&Path::new("/work/app").join(path));
        let artifact = |source: ArtifactSource| ResolvedArtifact {
            source,
            ..locked_artifact(&lockfile.packages["lib@home"], Path::new("/work/app"))
        };
        let directory = |path: &str| artifact(ArtifactSource::Directory { path: at(path) });
        let release = |refreshed: &[&str], artifact: &ResolvedArtifact, lock_use: &LockUse| {
            let refreshed = refreshed.iter().map(ToString::to_string).collect();
            LockPreferences::from_lockfile(&lockfile, &lockfile, &refreshed, Path::new("/work/app"))
                .locked_release(artifact, lock_use)
        };
        let moved = directory("../../home/you/lib");
        let own = own_release(&moved);
        let locked = own_release(&directory("../../home/me/lib"));

        for lock_use in [pinned("lib@home"), recorded("lib@home")] {
            assert_eq!(release(&[], &moved, &lock_use), locked);
            assert_eq!(release(&["lib@home"], &moved, &lock_use), own);
            let vendor = directory("vendor/lib");
            assert_eq!(release(&[], &vendor, &lock_use), own_release(&vendor));
            let tarball = artifact(ArtifactSource::LocalTarball {
                path: at("../../home/you/lib"),
            });
            assert_eq!(release(&[], &tarball, &lock_use), own);
        }
        for lock_use in [LockUse::Preferred, LockUse::Fresh, recorded("lib@old")] {
            assert_eq!(release(&[], &moved, &lock_use), own);
        }
    }

    #[test]
    fn test_refreshed_packages_only_answer_pins() {
        let refreshed = BTreeSet::from(["react@19.2.0".to_string(), "lib@git".to_string()]);
        let preferences = LockPreferences::from_lockfile(
            &lockfile(),
            &lockfile(),
            &refreshed,
            Path::new("/work/app"),
        );

        assert_eq!(
            version(&preferences, &LockUse::Preferred, ">=18"),
            Some("18.3.1".to_string())
        );
        assert_eq!(
            version(&preferences, &pinned("react@19.2.0"), ">=18"),
            Some("19.2.0".to_string())
        );
        // What keeps the other members of a workspace in place while one is updated.
        assert_eq!(
            version(&preferences, &recorded("react@19.2.0"), ">=18"),
            Some("19.2.0".to_string())
        );
        let url = "git+https://github.com/o/lib.git";
        assert_eq!(preferences.git_commit(&LockUse::Preferred, url), None);
        assert_eq!(
            preferences.git_commit(&pinned("lib@git"), url),
            Some("abc123")
        );
        assert_eq!(
            preferences.git_commit(&recorded("lib@git"), url),
            Some("abc123")
        );
    }

    fn tarball(url: &str, contents: Option<&[u8]>) -> LockedSource {
        LockedSource::Tarball {
            url: url.to_string(),
            integrity: contents.map(|contents| Integrity::sha512_of(contents).to_string()),
        }
    }

    #[test]
    fn test_tarballs_have_one_answer_per_url() {
        let mut lockfile = lockfile();
        for (key, source) in [
            ("ms@url", tarball("https://x.test/ms.tgz", None)),
            (
                "ms@url_x@1.0.0",
                tarball("https://x.test/ms.tgz", Some(b"ms")),
            ),
            ("old@url", tarball("https://x.test/old.tgz", None)),
            ("new@url", tarball("https://x.test/new.tgz", Some(b"new"))),
        ] {
            let package = LockedPackage::new("ms", "2.0.0", source);
            lockfile.packages.insert(key.to_string(), package);
        }
        let refreshed = BTreeSet::from(["new@url".to_string()]);
        let mut preferences = LockPreferences::from_lockfile(
            &lockfile,
            &lockfile,
            &refreshed,
            Path::new("/work/app"),
        );
        let ms = tarball("https://x.test/ms.tgz", None);
        let ms_hash = Ok(LockedTarball::Hash(Integrity::sha512_of(b"ms")));

        for lock_use in [LockUse::Preferred, pinned("ms@url"), recorded("ms@url")] {
            let answer = |url: &str| preferences.tarball(&lock_use, &tarball(url, None));

            assert_eq!(answer("https://x.test/ms.tgz"), ms_hash);
            assert_eq!(
                answer("https://x.test/old.tgz"),
                Ok(LockedTarball::WithoutHash)
            );
            assert_eq!(
                answer("https://x.test/new.tgz"),
                Ok(LockedTarball::Unlocked)
            );
            assert_eq!(
                answer("https://x.test/other.tgz"),
                Ok(LockedTarball::Unlocked)
            );
        }
        assert_eq!(
            preferences.tarball(&LockUse::Fresh, &ms),
            Ok(LockedTarball::Unlocked)
        );

        preferences.unlock_tarball(&tarball("https://x.test/ms.tgz", Some(b"ms")));
        assert_eq!(
            preferences.tarball(&recorded("ms@url"), &ms),
            Ok(LockedTarball::Unlocked)
        );
    }

    #[test]
    fn test_local_tarballs_are_found_by_path_then_by_key() {
        let local = |path: &str, contents: &[u8]| LockedSource::LocalTarball {
            path: path.to_string(),
            integrity: Some(Integrity::sha512_of(contents).to_string()),
        };
        let mut lockfile = lockfile();
        for (key, source) in [
            ("ms@home", local("../../home/me/ms.tgz", b"ms")),
            ("foo@vendor", local("vendor/foo.tgz", b"foo")),
        ] {
            let package = LockedPackage::new("ms", "2.0.0", source);
            lockfile.packages.insert(key.to_string(), package);
        }
        let preferences = LockPreferences::from_lockfile(
            &lockfile,
            &lockfile,
            &BTreeSet::new(),
            Path::new("/work/app"),
        );
        let hash = |contents: &[u8]| Ok(LockedTarball::Hash(Integrity::sha512_of(contents)));
        let answer = |lock_use: &LockUse, path: &str| preferences.local_tarball(lock_use, path);
        let elsewhere = "../../home/you/ms.tgz";

        for lock_use in [pinned("ms@home"), recorded("ms@home")] {
            assert_eq!(answer(&lock_use, elsewhere), hash(b"ms"));
            assert_eq!(answer(&lock_use, "vendor/foo.tgz"), hash(b"foo"));
        }
        assert_eq!(answer(&LockUse::Preferred, "vendor/foo.tgz"), hash(b"foo"));
        for lock_use in [LockUse::Preferred, recorded("react@18.3.1")] {
            assert_eq!(answer(&lock_use, elsewhere), Ok(LockedTarball::Unlocked));
        }
    }

    #[test]
    fn test_hashes_that_differ_or_cannot_be_read_are_broken() {
        let unreadable = |hash: &str| LockedSource::Tarball {
            url: "https://x.test/ms.tgz".to_string(),
            integrity: Some(hash.to_string()),
        };
        let locked = |contents: Option<&[u8]>| tarball("https://x.test/ms.tgz", contents);
        let hash = Ok(LockedTarball::Hash(Integrity::sha512_of(b"ms")));
        let cases = [
            (vec![locked(Some(b"ms")), locked(Some(b"ms"))], hash.clone()),
            (vec![locked(Some(b"ms")), locked(None)], hash),
            (
                vec![locked(Some(b"ms")), locked(Some(b"other")), locked(None)],
                Err(BrokenHash::Different),
            ),
            (
                vec![locked(Some(b"ms")), unreadable("md5-abc")],
                Err(BrokenHash::Different),
            ),
            (
                vec![locked(None), unreadable("md5-abc")],
                Err(BrokenHash::Unreadable("md5-abc".to_string())),
            ),
        ];
        for (sources, expected) in cases {
            let mut lockfile = Lockfile::default();
            for (index, source) in sources.into_iter().enumerate() {
                let package = LockedPackage::new("ms", "2.0.0", source);
                lockfile.packages.insert(format!("ms@{index}"), package);
            }
            let answer = |refreshed: &[&str], lock_use: &LockUse| {
                let refreshed = refreshed.iter().map(ToString::to_string).collect();
                LockPreferences::from_lockfile(
                    &lockfile,
                    &lockfile,
                    &refreshed,
                    Path::new("/work/app"),
                )
                .tarball(lock_use, &locked(None))
            };

            assert_eq!(answer(&[], &pinned("ms@0")), expected);
            assert_eq!(
                answer(&["ms@0"], &recorded("ms@0")),
                Ok(LockedTarball::Unlocked)
            );
            assert_eq!(answer(&[], &LockUse::Fresh), Ok(LockedTarball::Unlocked));
        }
    }

    #[test]
    fn test_accepting_new_tarballs_still_prefers_the_locked_hash() {
        let mut lockfile = Lockfile::default();
        for (key, source) in [
            ("ms@1", tarball("https://x.test/ms.tgz", Some(b"ms"))),
            ("old@1", tarball("https://x.test/old.tgz", None)),
            ("torn@1", tarball("https://x.test/torn.tgz", Some(b"one"))),
            ("torn@2", tarball("https://x.test/torn.tgz", Some(b"two"))),
            ("new@1", tarball("https://x.test/new.tgz", Some(b"new"))),
        ] {
            let package = LockedPackage::new("ms", "2.0.0", source);
            lockfile.packages.insert(key.to_string(), package);
        }
        let refreshed = BTreeSet::from(["new@1".to_string()]);
        let mut preferences = LockPreferences::from_lockfile(
            &lockfile,
            &lockfile,
            &refreshed,
            Path::new("/work/app"),
        );

        preferences.accept_new_tarballs();

        let answer = |url: &str| preferences.tarball(&LockUse::Preferred, &tarball(url, None));
        assert_eq!(
            answer("https://x.test/ms.tgz"),
            Ok(LockedTarball::HashOrNew(Integrity::sha512_of(b"ms")))
        );
        assert_eq!(
            answer("https://x.test/old.tgz"),
            Ok(LockedTarball::WithoutHash)
        );
        for url in ["https://x.test/torn.tgz", "https://x.test/new.tgz"] {
            assert_eq!(answer(url), Ok(LockedTarball::Unlocked), "{url}");
        }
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
