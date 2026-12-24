use anyhow::Context;
use contract::{PackageError, Result};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, path::Path};
use tokio::fs;

use crate::package_name::validate_dependency;

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PackageJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, deserialize_with = "string_entries")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scripts: Option<HashMap<String, String>>,
    #[serde(default, deserialize_with = "string_entries")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dependencies: Option<HashMap<String, String>>,
    #[serde(rename = "devDependencies")]
    #[serde(default, deserialize_with = "string_entries")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dev_dependencies: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dist: Option<PackageDist>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bin: Option<PackageBin>,
    #[serde(flatten)]
    pub other: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(untagged)]
pub enum PackageBin {
    String(String),
    Map(HashMap<String, String>),
}

/// A `peerDependencies` entry, optional when `peerDependenciesMeta` marks it so.
#[derive(Debug, Clone, PartialEq)]
pub struct PeerSpec {
    pub name: String,
    pub range: String,
    pub optional: bool,
}

impl PackageJson {
    /// The project's `trustedDependencies`: the dependencies allowed to run install scripts.
    pub fn trusted_dependencies(&self) -> Vec<String> {
        let mut trusted: Vec<String> = self
            .other
            .get("trustedDependencies")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|name| name.as_str().map(str::to_string))
            .collect();
        trusted.sort();
        trusted.dedup();
        trusted
    }

    /// The install-time scripts npm runs for a dependency, in order. A package with a
    /// `binding.gyp` and no `preinstall`/`install` script implicitly runs `node-gyp rebuild`.
    pub fn install_scripts(&self, package_dir: &Path) -> Vec<(&'static str, String)> {
        let script = |event: &str| {
            self.scripts
                .as_ref()
                .and_then(|scripts| scripts.get(event))
                .cloned()
        };
        let mut install = script("install");
        let has_explicit_build = script("preinstall").is_some() || install.is_some();
        if !has_explicit_build && package_dir.join("binding.gyp").is_file() {
            install = Some("node-gyp rebuild".to_string());
        }

        [
            ("preinstall", script("preinstall")),
            ("install", install),
            ("postinstall", script("postinstall")),
        ]
        .into_iter()
        .filter_map(|(event, script)| Some((event, script?)))
        .collect()
    }

    /// The globs of a `workspaces` field, making this a workspace root; `None` without one.
    pub fn workspace_patterns(&self) -> Option<Vec<String>> {
        crate::workspace::patterns_from_field(self.other.get("workspaces")?)
    }

    /// Whether the `workspaces` field lists its patterns as something other than an array.
    pub fn has_malformed_workspaces(&self) -> bool {
        let field = self.other.get("workspaces");
        field.is_some_and(crate::workspace::is_malformed_field)
    }

    /// `optionalDependencies`, read loosely like peers. npm installs these in place of a
    /// `dependencies` entry of the same name.
    pub fn optional_dependencies(&self) -> Vec<(String, String)> {
        let Some(optional) = self
            .other
            .get("optionalDependencies")
            .and_then(serde_json::Value::as_object)
        else {
            return Vec::new();
        };
        let mut dependencies: Vec<(String, String)> = optional
            .iter()
            .filter_map(|(name, spec)| Some((name.clone(), spec.as_str()?.to_string())))
            .collect();
        dependencies.sort();
        dependencies
    }

    /// Declared peers, sorted by name. Read loosely from the raw manifest, since registries
    /// serve these fields as-is.
    pub fn peer_dependencies(&self) -> Vec<PeerSpec> {
        let Some(peers) = self
            .other
            .get("peerDependencies")
            .and_then(serde_json::Value::as_object)
        else {
            return Vec::new();
        };
        let meta = self.other.get("peerDependenciesMeta");

        let mut specs: Vec<PeerSpec> = peers
            .iter()
            .filter_map(|(name, range)| {
                let optional = meta
                    .and_then(|meta| meta.get(name))
                    .and_then(|entry| entry.get("optional"))
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                Some(PeerSpec {
                    name: name.clone(),
                    range: range.as_str()?.to_string(),
                    optional,
                })
            })
            .collect();
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        specs
    }

    /// Checks the name of everything installed for this package: its dependencies, optional ones
    /// and peers.
    pub fn validate_dependency_names(&self, listed_by: &str) -> Result<()> {
        for (name, spec) in self.dependencies.iter().flatten() {
            validate_dependency(name, Some(spec), listed_by)?;
        }
        for (name, spec) in self.optional_dependencies() {
            validate_dependency(&name, Some(&spec), listed_by)?;
        }
        for peer in self.peer_dependencies() {
            validate_dependency(&peer.name, Some(&peer.range), listed_by)?;
        }
        Ok(())
    }

    pub async fn from_file(package_json_path: &Path) -> Result<Self> {
        if !package_json_path.exists() {
            return Err(PackageError::NoPackageJson.into());
        }

        let content = fs::read_to_string(package_json_path)
            .await
            .with_context(|| format!("could not read {}", package_json_path.display()))?;
        let package_json: PackageJson = serde_json::from_str(&content)
            .with_context(|| format!("failed to parse {}", package_json_path.display()))?;
        Ok(package_json)
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct PackageDist {
    pub tarball: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub integrity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shasum: Option<String>,
}

/// Published manifests are loosely typed: some old ones put objects among their scripts
/// (`"blanket": { "pattern": … }`). Like npm, only the string entries count.
fn string_entries<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<HashMap<String, String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    let serde_json::Value::Object(entries) = value else {
        return Ok(None);
    };
    let strings = entries
        .into_iter()
        .filter_map(|(key, value)| match value {
            serde_json::Value::String(text) => Some((key, text)),
            _ => None,
        })
        .collect();
    Ok(Some(strings))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reads_peer_dependencies_and_optional_meta() {
        let manifest: PackageJson = serde_json::from_str(
            r#"{
                "peerDependencies": { "react": "^18 || ^19", "react-native": "*", "bad": 1 },
                "peerDependenciesMeta": { "react-native": { "optional": true } }
            }"#,
        )
        .unwrap();

        assert_eq!(
            manifest.peer_dependencies(),
            [
                PeerSpec {
                    name: "react".to_string(),
                    range: "^18 || ^19".to_string(),
                    optional: false,
                },
                PeerSpec {
                    name: "react-native".to_string(),
                    range: "*".to_string(),
                    optional: true,
                },
            ]
        );
    }

    #[test]
    fn test_reads_optional_dependencies() {
        let manifest: PackageJson = serde_json::from_str(
            r#"{ "optionalDependencies": { "fsevents": "~2.3.2", "@esbuild/darwin-arm64": "0.25.0", "bad": 1 } }"#,
        )
        .unwrap();

        assert_eq!(
            manifest.optional_dependencies(),
            [
                ("@esbuild/darwin-arm64".to_string(), "0.25.0".to_string()),
                ("fsevents".to_string(), "~2.3.2".to_string()),
            ]
        );
    }

    #[test]
    fn test_reads_trusted_dependencies() {
        let manifest: PackageJson = serde_json::from_str(
            r#"{ "trustedDependencies": ["esbuild", "bcrypt", "esbuild", 1] }"#,
        )
        .unwrap();
        assert_eq!(manifest.trusted_dependencies(), ["bcrypt", "esbuild"]);
    }

    #[test]
    fn test_ignores_entries_that_are_not_strings() {
        let manifest: PackageJson = serde_json::from_str(
            r#"{
                "scripts": { "test": "mocha", "blanket": { "pattern": ["/lib/"] } },
                "dependencies": { "ms": "^2.0.0", "broken": {} },
                "devDependencies": []
            }"#,
        )
        .unwrap();

        assert_eq!(
            manifest.scripts,
            Some(HashMap::from([("test".to_string(), "mocha".to_string())]))
        );
        assert_eq!(
            manifest.dependencies,
            Some(HashMap::from([("ms".to_string(), "^2.0.0".to_string())]))
        );
        assert_eq!(manifest.dev_dependencies, None);
    }

    #[test]
    fn test_install_scripts_in_order_with_implicit_node_gyp() {
        let dir = tempfile::tempdir().unwrap();
        let manifest: PackageJson = serde_json::from_str(
            r#"{ "scripts": { "postinstall": "node setup.js", "test": "jest" } }"#,
        )
        .unwrap();
        assert_eq!(
            manifest.install_scripts(dir.path()),
            [("postinstall", "node setup.js".to_string())]
        );

        std::fs::write(dir.path().join("binding.gyp"), "{}").unwrap();
        assert_eq!(
            manifest.install_scripts(dir.path()),
            [
                ("install", "node-gyp rebuild".to_string()),
                ("postinstall", "node setup.js".to_string()),
            ]
        );

        let explicit: PackageJson =
            serde_json::from_str(r#"{ "scripts": { "install": "prebuild-install" } }"#).unwrap();
        assert_eq!(
            explicit.install_scripts(dir.path()),
            [("install", "prebuild-install".to_string())]
        );
    }

    #[test]
    fn test_tolerates_loosely_typed_metadata_fields() {
        let manifest: PackageJson = serde_json::from_str(
            r#"{ "name": "lodash", "keywords": "modules, stdlib, util", "description": ["odd"] }"#,
        )
        .unwrap();
        assert_eq!(manifest.name.as_deref(), Some("lodash"));
    }
}
