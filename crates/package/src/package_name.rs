use contract::PackageError;

use crate::DependencySpec;

/// Entries of `node_modules` that a package of the same name would replace.
const RESERVED_NAMES: [&str; 3] = [".bin", ".craft", "node_modules"];

/// Fails unless `name` is safe to use as a path below `node_modules`: `name` or `@scope/name`.
/// npm's further rules aren't enforced, since old packages break them.
pub fn validate_name(name: &str) -> Result<(), PackageError> {
    if is_valid(name) {
        return Ok(());
    }
    Err(PackageError::InvalidName {
        name: name.to_string(),
    })
}

/// Checks a dependency's name, and the package it stands for when it is an `npm:` alias.
pub(crate) fn validate_dependency(
    name: &str,
    spec: Option<&str>,
    listed_by: &str,
) -> Result<(), PackageError> {
    let alias_target = match DependencySpec::parse(name, spec) {
        Ok(DependencySpec::Alias { name, .. }) => Some(name),
        _ => None,
    };
    let names = [Some(name), alias_target.as_deref()];
    match names.into_iter().flatten().find(|name| !is_valid(name)) {
        Some(invalid) => Err(PackageError::InvalidDependencyName {
            name: invalid.to_string(),
            listed_by: listed_by.to_string(),
        }),
        None => Ok(()),
    }
}

/// Whether an install failed because of a package name. That is never skipped, not even for an
/// optional dependency: such a name is an attack or a mistake worth hearing about.
pub fn is_invalid_name(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref(),
        Some(PackageError::InvalidName { .. } | PackageError::InvalidDependencyName { .. })
    )
}

fn is_valid(name: &str) -> bool {
    if let Some(scoped) = name.strip_prefix('@') {
        return scoped
            .split_once('/')
            .is_some_and(|(scope, name)| is_valid_part(scope) && is_valid_part(name));
    }
    let is_reserved = RESERVED_NAMES
        .iter()
        .any(|reserved| on_disk(name).eq_ignore_ascii_case(reserved));
    is_valid_part(name) && !is_reserved
}

fn is_valid_part(part: &str) -> bool {
    let has_separator = part.contains(['/', '\\', '\0']);
    let has_stream_or_drive = cfg!(windows) && part.contains(':');
    let is_dots = matches!(part, "." | "..");
    !on_disk(part).is_empty() && !is_dots && !has_separator && !has_stream_or_drive
}

/// The file name the system uses for `part`: Windows drops trailing dots and spaces.
fn on_disk(part: &str) -> &str {
    if cfg!(windows) {
        part.trim_end_matches(['.', ' '])
    } else {
        part
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_accepts_names_npm_no_longer_would() {
        for name in [
            "ms",
            "@types/node",
            "JSONStream",
            "lodash.merge",
            ".hidden",
            "_under",
            "with space",
            "crazy!~*'()",
            "node_modules_x",
            "@scope/node_modules",
            "...a",
        ] {
            assert!(validate_name(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn test_rejects_names_that_lead_elsewhere() {
        for name in [
            "",
            ".",
            "..",
            "../src",
            "a/b",
            "a/../../b",
            "/etc",
            "..\\src",
            "a\0b",
            "@",
            "@scope",
            "@scope/",
            "@/name",
            "@../name",
            "@scope/..",
            "@scope/.",
            "@scope/a/b",
            "@scope/../../src",
            ".bin",
            ".craft",
            "node_modules",
            "Node_Modules",
        ] {
            assert!(validate_name(name).is_err(), "{name}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_rejects_what_windows_reads_as_another_path() {
        for name in ["C:", "a:b", ".. ", "...", ".bin.", "@scope/.. "] {
            assert!(validate_name(name).is_err(), "{name}");
        }
    }

    #[test]
    fn test_checks_alias_targets() {
        let error = validate_dependency("ok", Some("npm:../../src@^1"), "evil@1.0.0").unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid package name \"../../src\" in the dependencies of evil@1.0.0"
        );
        assert!(validate_dependency("ok", Some("npm:@types/node@^1"), "x").is_ok());
        assert!(validate_dependency("ok", Some("file:../other"), "x").is_ok());
    }

    #[test]
    fn test_finds_the_name_error_under_other_context() {
        let error = anyhow::Error::new(validate_name("..").unwrap_err()).context("failed");
        assert!(is_invalid_name(&error));
        assert!(!is_invalid_name(&anyhow::anyhow!("offline")));
    }
}
