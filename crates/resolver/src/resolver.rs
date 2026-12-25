use crate::locked::{LockPreferences, RecordedDependencies};
use crate::sources::{
    resolve_directory, resolve_git, resolve_link, resolve_local_tarball, resolve_path,
    resolve_remote_tarball,
};
use crate::{ArtifactSource, NpmResolver, ResolvedArtifact, download_artifact::DownloadArtifact};
use anyhow::{Context as _, anyhow};
use contract::{Context, LockfileError, Result, SpecError};
use lockfile::Lockfile;
use network::Network;
use package::{DependencySpec, InstallPackage, LockUse};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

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
        }
    }

    /// Answers requests from `lockfile` as their [`package::LockUse`] allows. The packages under
    /// the `refreshed` keys are not preferred for anything; they answer only requests that
    /// name their key.
    pub fn with_lockfile(mut self, lockfile: &Lockfile, refreshed: &BTreeSet<String>) -> Self {
        self.locked = LockPreferences::from_lockfile(lockfile, refreshed, &self.context.root);
        self
    }

    pub fn frozen(mut self) -> Self {
        self.is_frozen = true;
        self
    }

    /// What craft.lock says `artifact`'s own dependencies resolved to; `None` when it lacks the
    /// package or the package is being refreshed.
    pub fn recorded_dependencies(
        &self,
        artifact: &ResolvedArtifact,
    ) -> Option<RecordedDependencies> {
        self.locked.recorded_dependencies(artifact).cloned()
    }

    /// `package`, a peer nobody provides, asking for the first of the recorded `keys` that fits it.
    /// A frozen install asks for one without an entry first, which then fails.
    pub fn with_recorded_peer(&self, package: InstallPackage, keys: &[String]) -> InstallPackage {
        let Ok(spec) = DependencySpec::parse(&package.name, package.version.as_deref()) else {
            return package;
        };
        let answers = |key: &&String| {
            let is_lost = self.locked.has_lost(&LockUse::Recorded(key.to_string()));
            let is_reported = self.is_frozen && is_lost;
            is_reported || self.locked.fits(key, &spec)
        };
        match keys.iter().find(answers) {
            Some(key) => package.recorded(key),
            None => package,
        }
    }

    /// The versions craft.lock has for a peer that `artifact` brings itself, lowest first, when a
    /// frozen install finds several: it installs one for all and can't correct craft.lock.
    pub fn conflicting_peer_versions(&self, artifact: &ResolvedArtifact, peer: &str) -> Vec<&str> {
        if !self.is_frozen {
            return Vec::new();
        }
        let recorded = self.locked.recorded_dependencies(artifact);
        let versions = recorded
            .and_then(|recorded| recorded.peers.get(peer))
            .map(|keys| self.locked.versions_of(keys))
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
                let path = resolve_path(base_dir, path);
                if path.is_file() {
                    resolve_local_tarball(&self.context, requested_name, path).await
                } else {
                    resolve_directory(requested_name, path).await
                }
            }
            DependencySpec::Link { path, .. } => {
                resolve_link(requested_name, resolve_path(base_dir, path)).await
            }
            DependencySpec::Tarball { url, .. } => {
                resolve_remote_tarball(&self.context, &self.network, requested_name, url).await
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
