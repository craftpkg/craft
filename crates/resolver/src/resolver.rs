use crate::locked::{BrokenHash, LockPreferences, LockedTarball, RecordedDependencies, Release};
use crate::sources::{
    RemoteTarball, fetch_remote_tarball, resolve_directory, resolve_git, resolve_link,
    resolve_local_tarball, resolve_path, root_relative, stored_tarball,
};
use crate::{ArtifactSource, NpmResolver, ResolvedArtifact, download_artifact::DownloadArtifact};
use anyhow::{Context as _, anyhow, bail};
use contract::{Context, IntegrityError, LockfileError, Result, SpecError, UpdateHint};
use lockfile::{LockedSource, Lockfile};
use network::{Integrity, Network};
use package::{DependencySpec, InstallPackage, LockUse};
use std::collections::{BTreeSet, HashMap};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

type TarballSlot = Arc<Mutex<Option<RemoteTarball>>>;

#[derive(Debug)]
pub struct Resolver {
    npm_resolver: NpmResolver,
    locked: LockPreferences,
    /// Frozen installs may only use what craft.lock records; anything else is an error.
    is_frozen: bool,
    network: Network,
    context: Context,
    // File-level locks to prevent concurrent downloads to the same file
    download_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    // One slot per tarball URL, so each is downloaded once and has the same contents for all.
    remote_tarballs: Mutex<HashMap<String, TarballSlot>>,
}

impl Resolver {
    pub fn new(context: &Context) -> Self {
        Self {
            npm_resolver: NpmResolver::new(context.registry.clone(), context.metadata_cache_dir()),
            locked: LockPreferences::default(),
            is_frozen: false,
            network: Network::new(&context.registry),
            context: context.clone(),
            download_locks: Arc::new(Mutex::new(HashMap::new())),
            remote_tarballs: Mutex::new(HashMap::new()),
        }
    }

    /// Answers requests from `lockfile` as their [`package::LockUse`] allows. The packages under
    /// the `refreshed` keys are not preferred for anything; they answer only requests that
    /// name their key. `installed` is the part of `lockfile` that is being installed.
    pub fn with_lockfile(
        mut self,
        lockfile: &Lockfile,
        installed: &Lockfile,
        refreshed: &BTreeSet<String>,
    ) -> Self {
        let root = &self.context.root;
        self.locked = LockPreferences::from_lockfile(lockfile, installed, refreshed, root);
        self
    }

    /// Lets the tarball URLs that `packages` ask for afresh have new contents, for every package
    /// that depends on them.
    pub fn accepting_fresh<'p>(
        mut self,
        packages: impl IntoIterator<Item = &'p InstallPackage>,
    ) -> Self {
        let fresh = packages
            .into_iter()
            .filter(|package| package.lock_use == LockUse::Fresh);
        for package in fresh {
            let spec = DependencySpec::parse(&package.name, package.version.as_deref());
            if let Ok(DependencySpec::Tarball { url, .. }) = spec {
                self.locked.unlock_tarball(&tarball_source(&url));
            }
        }
        self
    }

    /// Lets every tarball in craft.lock have new contents. Those that aren't refreshed or asked for
    /// afresh keep the locked ones where that needs no download.
    pub fn accepting_new_tarballs(mut self) -> Self {
        self.locked.accept_new_tarballs();
        self
    }

    pub fn frozen(mut self) -> Self {
        self.is_frozen = true;
        self
    }

    /// The locked package that answers for the dependencies of `artifact`, which `package` asked
    /// for: itself, or for a local one possibly the same package at the path of another machine.
    pub fn locked_release(&self, artifact: &ResolvedArtifact, package: &InstallPackage) -> Release {
        self.locked.locked_release(artifact, &package.lock_use)
    }

    /// What craft.lock says the dependencies of `release` resolved to; `None` when it lacks the
    /// package or the package is being refreshed.
    pub fn recorded_dependencies(&self, release: &Release) -> Option<RecordedDependencies> {
        self.locked.recorded_dependencies(release).cloned()
    }

    /// `package`, a peer nobody provides, asking for the first of the recorded `keys` that fits it.
    /// A frozen install asks for one without an entry first, which then fails, and for exactly the
    /// first one when none fits.
    pub fn with_recorded_peer(&self, package: InstallPackage, keys: &[String]) -> InstallPackage {
        let Ok(spec) = DependencySpec::parse(&package.name, package.version.as_deref()) else {
            return package;
        };
        let answers = |key: &&String| {
            let is_lost = self.locked.has_lost(&LockUse::Recorded(key.to_string()));
            let is_reported = self.is_frozen && is_lost;
            is_reported || self.locked.fits(key, &spec)
        };
        if let Some(key) = keys.iter().find(answers) {
            return package.recorded(key);
        }
        let first = keys.first().filter(|_| self.is_frozen);
        let exact = first.and_then(|key| Some((key, self.locked.exact_spec(key)?)));
        match exact {
            Some((key, spec)) => {
                InstallPackage::new(package.name, Some(spec), package.is_dev).recorded(key)
            }
            None => package,
        }
    }

    /// The versions craft.lock has for a peer that `release` brings itself, lowest first, when a
    /// frozen install finds several: it installs one for all and can't correct craft.lock.
    pub fn conflicting_peer_versions(&self, release: &Release, peer: &str) -> Vec<String> {
        if !self.is_frozen {
            return Vec::new();
        }
        let recorded = self.locked.recorded_dependencies(release);
        let versions = recorded
            .and_then(|recorded| recorded.peers.get(peer))
            .map(|keys| self.locked.labels_of(keys, peer))
            .unwrap_or_default();
        if versions.len() > 1 {
            versions
        } else {
            Vec::new()
        }
    }

    /// Resolves registry specs against craft.lock, then the registry; local and URL specs are copied or
    /// extracted into the store here, since their name, version and dependencies come from
    /// their own package.json.
    pub async fn resolve(&self, package: &InstallPackage) -> Result<ResolvedArtifact> {
        let spec = DependencySpec::parse(&package.name, package.version.as_deref())?;
        let requested_name = package.version.is_some().then_some(package.name.as_str());
        let base_dir = package.base_dir.as_deref().unwrap_or(&self.context.project);

        let is_lost = self.is_frozen && self.locked.has_lost(&package.lock_use);
        if is_lost {
            return Err(LockfileError::EntryLost {
                dependency: package.to_string(),
            }
            .into());
        }

        match &spec {
            DependencySpec::Registry { name, requirement }
            | DependencySpec::Alias {
                name, requirement, ..
            } => {
                let locked = self.locked.registry(&package.lock_use, name, requirement);
                if let Some(artifact) = locked {
                    debug::info!("Using locked {name}@{}", artifact.version);
                    return Ok(artifact);
                }
                if self.is_frozen {
                    return Err(LockfileError::NotLocked {
                        dependency: package.to_string(),
                    }
                    .into());
                }
                debug::info!("Resolving npm package: {name}@{requirement}");
                self.npm_resolver.resolve(name, requirement).await
            }
            DependencySpec::File { path, .. } => {
                self.resolve_file(package, requested_name, resolve_path(base_dir, path))
                    .await
            }
            DependencySpec::Link { path, .. } => {
                resolve_link(requested_name, resolve_path(base_dir, path)).await
            }
            DependencySpec::Tarball { url, .. } => {
                self.resolve_remote_tarball(package, requested_name, url)
                    .await
            }
            DependencySpec::Git { url, .. } => {
                let locked_commit = self.locked.git_commit(&package.lock_use, url);
                if self.is_frozen && locked_commit.is_none() {
                    return Err(LockfileError::NotLocked {
                        dependency: package.to_string(),
                    }
                    .into());
                }
                resolve_git(
                    &self.context,
                    &self.network,
                    requested_name,
                    url,
                    locked_commit,
                )
                .await
            }
            DependencySpec::Workspace { .. } => Err(SpecError::OutsideWorkspace {
                dependency: package.to_string(),
            }
            .into()),
        }
    }

    /// `file:<path>`, a tarball or a directory. A frozen install accepts neither in place of the
    /// other.
    async fn resolve_file(
        &self,
        package: &InstallPackage,
        requested_name: Option<&str>,
        path: PathBuf,
    ) -> Result<ResolvedArtifact> {
        let metadata = match tokio::fs::metadata(&path).await {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                bail!("{} does not exist", path.display())
            }
            metadata => metadata.with_context(|| format!("failed to read {}", path.display()))?,
        };
        if metadata.is_file() {
            let required = self.required_contents(package, &path)?;
            return resolve_local_tarball(&self.context, requested_name, path, required.as_ref())
                .await;
        }

        if self.is_frozen {
            let path = root_relative(&path, &self.context.root);
            let locked = self.locked.local_tarball(&package.lock_use, &path);
            if locked != Ok(LockedTarball::Unlocked) {
                return Err(LockfileError::TarballIsDirectory { path }.into());
            }
        }
        resolve_directory(requested_name, path).await
    }

    /// The hash that the local tarball at `path` must have. Only frozen installs require one; others
    /// take the file as it is.
    fn required_contents(
        &self,
        package: &InstallPackage,
        path: &Path,
    ) -> Result<Option<Integrity>> {
        if !self.is_frozen {
            return Ok(None);
        }
        let path = root_relative(path, &self.context.root);
        let locked = self
            .locked
            .local_tarball(&package.lock_use, &path)
            .map_err(|broken| broken_hash(broken, path, UpdateHint::Install))?;
        match locked {
            LockedTarball::Hash(hash) | LockedTarball::HashOrNew(hash) => Ok(Some(hash)),
            LockedTarball::WithoutHash => Ok(None),
            LockedTarball::Unlocked => Err(LockfileError::NotLocked {
                dependency: package.to_string(),
            }
            .into()),
        }
    }

    async fn resolve_remote_tarball(
        &self,
        package: &InstallPackage,
        requested_name: Option<&str>,
        url: &str,
    ) -> Result<ResolvedArtifact> {
        let locked = self
            .locked
            .tarball(&package.lock_use, &tarball_source(url))
            .map_err(|broken| broken_hash(broken, url.to_string(), update_hint(package)))?;
        let is_missing = self.is_frozen && locked == LockedTarball::Unlocked;
        if is_missing {
            return Err(LockfileError::NotLocked {
                dependency: package.to_string(),
            }
            .into());
        }

        match self.remote_tarball(url, &locked).await? {
            RemoteTarball::Stored(integrity) => {
                let source = ArtifactSource::Tarball {
                    url: url.to_string(),
                };
                stored_tarball(&self.context, requested_name, source, integrity).await
            }
            RemoteTarball::Changed { expected, actual } => Err(LockfileError::TarballChanged {
                expected,
                actual,
                hint: update_hint(package),
            }
            .into()),
        }
    }

    async fn remote_tarball(&self, url: &str, locked: &LockedTarball) -> Result<RemoteTarball> {
        let slot = {
            let mut tarballs = self.remote_tarballs.lock().await;
            tarballs.entry(url.to_string()).or_default().clone()
        };
        let mut fetched = slot.lock().await;
        if let Some(tarball) = fetched.as_ref() {
            return Ok(tarball.clone());
        }
        let network_mode = self.context.registry.network_mode;
        let tarball =
            fetch_remote_tarball(&self.context, &self.network, network_mode, url, locked).await?;
        Ok(fetched.insert(tarball).clone())
    }

    pub async fn download(
        &self,
        artifact: &ResolvedArtifact,
    ) -> contract::Result<DownloadArtifact> {
        let ArtifactSource::Registry { tarball_url } = &artifact.source else {
            return Err(anyhow!("{artifact} is not a registry package"));
        };
        let file_path = tarball_path(&artifact.package_dir(&self.context));

        let file_lock = {
            let mut locks = self.download_locks.lock().await;
            locks
                .entry(file_path.display().to_string())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = file_lock.lock().await;

        debug::info!("Downloading {} to: {:?}", artifact.name, file_path);

        if let Some(parent) = file_path.parent() {
            fsutil::ensure_dir(parent).await?;
        }

        self.network
            .download(tarball_url, file_path.clone(), artifact.integrity.as_ref())
            .await
            .with_context(|| {
                format!("failed to download {}@{}", artifact.name, artifact.version)
            })?;

        debug::info!("Successfully downloaded {}", artifact.name);

        Ok(DownloadArtifact {
            key: artifact.to_cache_key(),
            path: file_path,
        })
    }
}

fn tarball_source(url: &str) -> LockedSource {
    LockedSource::Tarball {
        url: url.to_string(),
        integrity: None,
    }
}

fn broken_hash(broken: BrokenHash, address: String, hint: UpdateHint) -> LockfileError {
    match broken {
        BrokenHash::Different => LockfileError::DifferentHashes { address, hint },
        BrokenHash::Unreadable(integrity) => LockfileError::UnreadableHash {
            error: IntegrityError::Invalid { integrity },
            hint,
        },
    }
}

/// How to accept new contents for the tarball at the URL `package` asks for. Pinned ones are
/// dependencies of the project, which can be updated by name; others may be deeper, or not in
/// craft.lock by name.
fn update_hint(package: &InstallPackage) -> UpdateHint {
    match package.lock_use {
        LockUse::Pinned(_) => UpdateHint::Update {
            name: Some(package.name.clone()),
            member: None,
        },
        _ => UpdateHint::everything(),
    }
}

/// Where a store entry's tarball is downloaded to before extraction: beside the entry, so the
/// rename that publishes it never crosses filesystems.
fn tarball_path(package_dir: &Path) -> PathBuf {
    let mut path = package_dir.as_os_str().to_os_string();
    path.push(process_download_suffix());
    PathBuf::from(path)
}

/// Each process downloads under its own name, because installs sharing a store delete their
/// tarball once extracted and would otherwise delete another process's download.
pub(crate) fn process_download_suffix() -> String {
    format!(".{}.tgz", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_context() -> Context {
        Context::new(
            std::env::temp_dir(),
            std::env::temp_dir().join(".craft"),
            false,
        )
    }

    #[tokio::test]
    async fn test_workspace_specs_outside_the_workspace_are_reported() {
        let resolver = Resolver::new(&temp_context());
        let cases = [(
            "lib",
            Some("workspace:*"),
            "lib@workspace:* can't be installed: workspace: only works in the packages of the workspace",
        )];

        for (name, spec, message) in cases {
            let pkg = InstallPackage::new(name.to_string(), spec.map(str::to_string), false);
            let error = resolver.resolve(&pkg).await.unwrap_err();
            assert_eq!(error.to_string(), message);
        }
    }

    #[tokio::test]
    async fn test_invalid_spec_is_reported() {
        let resolver = Resolver::new(&temp_context());
        let pkg = InstallPackage::new(
            "react".to_string(),
            Some("not a version".to_string()),
            false,
        );

        let error = resolver.resolve(&pkg).await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "invalid dependency spec: react@not a version"
        );
    }

    #[tokio::test]
    #[ignore = "requires network access to registry.npmjs.org"]
    async fn test_resolve_npm_package() {
        let pkg = InstallPackage::new("react".to_string(), Some("17.0.2".to_string()), false);
        let resolver = Resolver::new(&temp_context());

        let artifact = resolver
            .resolve(&pkg)
            .await
            .expect("Failed to resolve npm package");

        assert_eq!(artifact.name, "react");
        assert_eq!(artifact.version, "17.0.2");
    }

    #[tokio::test]
    #[ignore = "requires network access to registry.npmjs.org"]
    async fn test_resolve_npm_latest() {
        let pkg = InstallPackage::new("express".to_string(), None, false);
        let resolver = Resolver::new(&temp_context());

        let artifact = resolver
            .resolve(&pkg)
            .await
            .expect("Failed to resolve express package");

        assert_eq!(artifact.name, "express");
        assert!(!artifact.version.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires network access to registry.npmjs.org"]
    async fn test_resolve_npm_alias() {
        let pkg = InstallPackage::new(
            "wrap-ansi-cjs".to_string(),
            Some("npm:wrap-ansi@^7.0.0".to_string()),
            false,
        );
        let resolver = Resolver::new(&temp_context());

        let artifact = resolver
            .resolve(&pkg)
            .await
            .expect("Failed to resolve npm alias");

        assert_eq!(artifact.name, "wrap-ansi");
        assert!(artifact.version.starts_with("7."));
    }
}
