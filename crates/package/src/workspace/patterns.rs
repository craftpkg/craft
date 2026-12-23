use contract::{Result, WorkspaceError};
use globset::{Glob, GlobBuilder, GlobMatcher, GlobSet, GlobSetBuilder};
use serde_json::Value;

const GLOB_CHARACTERS: [char; 4] = ['*', '?', '[', '{'];

/// The `workspaces` globs of a root `package.json`, matched against directories written relative
/// to the root with `/` separators. `!` negates a pattern.
#[derive(Debug, Clone)]
pub struct WorkspacePatterns {
    include: Vec<Pattern>,
    exclude: GlobSet,
}

#[derive(Debug, Clone)]
struct Pattern {
    source: String,
    matcher: GlobMatcher,
    segments: Vec<Segment>,
}

/// One `/`-separated part of a pattern, used to skip directories no match can be inside.
#[derive(Debug, Clone)]
enum Segment {
    Name(GlobMatcher),
    AnyDepth,
}

impl WorkspacePatterns {
    pub fn parse(patterns: &[String]) -> Result<Self> {
        let mut include = Vec::new();
        let mut exclude = GlobSetBuilder::new();
        for raw in patterns {
            let (is_negated, pattern) = match raw.trim().strip_prefix('!') {
                Some(negated) => (true, normalize(negated)),
                None => (false, normalize(raw)),
            };
            if pattern.is_empty() {
                continue;
            }
            let escapes_root =
                pattern.starts_with('/') || pattern.split('/').any(|part| part == "..");
            if escapes_root {
                return Err(invalid(raw, "patterns must stay inside the workspace"));
            }

            let glob = build_glob(raw, &pattern)?;
            if is_negated {
                exclude.add(glob);
            } else {
                include.push(Pattern {
                    matcher: glob.compile_matcher(),
                    segments: segments(raw, &pattern)?,
                    source: pattern,
                });
            }
        }
        let exclude = exclude
            .build()
            .map_err(|error| invalid(&patterns.join(", "), &error.to_string()))?;
        Ok(Self { include, exclude })
    }

    /// Whether the directory at `dir` (relative to the root) is a workspace package. The root
    /// itself, hidden directories and anything in `node_modules` never are.
    pub fn matches(&self, dir: &str) -> bool {
        let is_candidate = !dir.is_empty() && dir.split('/').all(is_searchable);
        is_candidate
            && self
                .include
                .iter()
                .any(|pattern| pattern.matcher.is_match(dir))
            && !self.exclude.is_match(dir)
    }

    /// Whether `dir` or a directory below it can match, so discovery can skip the rest.
    pub fn may_contain(&self, dir: &[String]) -> bool {
        dir.iter().all(|part| is_searchable(part))
            && self.include.iter().any(|pattern| pattern.may_contain(dir))
    }

    /// Patterns naming one directory, without wildcards.
    pub fn literal_dirs(&self) -> impl Iterator<Item = &str> {
        self.include
            .iter()
            .map(|pattern| pattern.source.as_str())
            .filter(|source| !source.contains(GLOB_CHARACTERS))
    }
}

impl Pattern {
    fn may_contain(&self, dir: &[String]) -> bool {
        for (index, part) in dir.iter().enumerate() {
            match self.segments.get(index) {
                None => return false,
                Some(Segment::AnyDepth) => return true,
                Some(Segment::Name(matcher)) if !matcher.is_match(part) => return false,
                Some(Segment::Name(_)) => {}
            }
        }
        true
    }
}

/// The patterns of a `workspaces` field: npm's array, or Yarn's `{ "packages": [...] }`. `None`
/// when the field is missing or has another shape.
pub(crate) fn patterns_from_field(field: &Value) -> Option<Vec<String>> {
    let globs = listed_patterns(field)?.as_array()?;
    Some(
        globs
            .iter()
            .filter_map(|glob| glob.as_str().map(str::to_string))
            .collect(),
    )
}

/// Whether a `workspaces` field lists its patterns as something other than an array.
pub(crate) fn is_malformed_field(field: &Value) -> bool {
    listed_patterns(field).is_some_and(|patterns| !patterns.is_array())
}

fn listed_patterns(field: &Value) -> Option<&Value> {
    match field {
        Value::Object(config) => config.get("packages"),
        _ => Some(field),
    }
}

fn is_searchable(part: &str) -> bool {
    !part.starts_with('.') && part != "node_modules"
}

fn normalize(pattern: &str) -> String {
    let mut pattern = pattern.trim().replace('\\', "/");
    while let Some(rest) = pattern.strip_prefix("./") {
        pattern = rest.to_string();
    }
    pattern.trim_end_matches('/').to_string()
}

fn build_glob(raw: &str, pattern: &str) -> Result<Glob> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map_err(|error| invalid(raw, error.kind().to_string().as_str()))
}

/// A brace can hold a `/`, so a pattern with one is searched to any depth.
fn segments(raw: &str, pattern: &str) -> Result<Vec<Segment>> {
    if pattern.contains('{') {
        return Ok(vec![Segment::AnyDepth]);
    }
    pattern
        .split('/')
        .map(|part| {
            if part.contains("**") {
                return Ok(Segment::AnyDepth);
            }
            Ok(Segment::Name(build_glob(raw, part)?.compile_matcher()))
        })
        .collect()
}

fn invalid(pattern: &str, reason: &str) -> anyhow::Error {
    WorkspaceError::InvalidPattern {
        pattern: pattern.to_string(),
        reason: reason.to_string(),
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn patterns(globs: &[&str]) -> WorkspacePatterns {
        let globs: Vec<String> = globs.iter().map(|glob| glob.to_string()).collect();
        WorkspacePatterns::parse(&globs).unwrap()
    }

    fn dir(path: &str) -> Vec<String> {
        path.split('/').map(str::to_string).collect()
    }

    #[test]
    fn test_star_matches_one_level() {
        let patterns = patterns(&["packages/*"]);

        assert!(patterns.matches("packages/ui"));
        assert!(!patterns.matches("packages/ui/nested"));
        assert!(!patterns.matches("packages"));
        assert!(!patterns.matches("apps/web"));
    }

    #[test]
    fn test_double_star_matches_any_depth() {
        let patterns = patterns(&["packages/**"]);

        assert!(patterns.matches("packages/ui"));
        assert!(patterns.matches("packages/ui/nested"));
    }

    #[test]
    fn test_negated_patterns_exclude() {
        let patterns = patterns(&["packages/*", "!packages/legacy"]);

        assert!(patterns.matches("packages/ui"));
        assert!(!patterns.matches("packages/legacy"));
    }

    #[test]
    fn test_normalizes_dot_slash_and_trailing_slash() {
        let patterns = patterns(&["./apps/*/", "tools\\cli"]);

        assert!(patterns.matches("apps/web"));
        assert!(patterns.matches("tools/cli"));
        assert_eq!(patterns.literal_dirs().collect::<Vec<_>>(), ["tools/cli"]);
    }

    #[test]
    fn test_braces_and_classes() {
        let patterns = patterns(&["{apps,tools}/*", "packages/ui-[ab]"]);

        assert!(patterns.matches("apps/web"));
        assert!(patterns.matches("tools/cli"));
        assert!(patterns.matches("packages/ui-a"));
        assert!(!patterns.matches("packages/ui-c"));
    }

    #[test]
    fn test_never_matches_the_root_hidden_dirs_or_node_modules() {
        let patterns = patterns(&["*", "**"]);

        assert!(!patterns.matches(""));
        assert!(!patterns.matches(".github"));
        assert!(!patterns.matches("node_modules"));
        assert!(!patterns.matches("packages/ui/node_modules/react"));
        assert!(patterns.matches("packages"));
    }

    #[test]
    fn test_may_contain_skips_unrelated_directories() {
        let patterns = patterns(&["packages/*", "apps/web"]);

        assert!(patterns.may_contain(&dir("packages")));
        assert!(patterns.may_contain(&dir("packages/ui")));
        assert!(!patterns.may_contain(&dir("packages/ui/src")));
        assert!(patterns.may_contain(&dir("apps")));
        assert!(!patterns.may_contain(&dir("apps/docs")));
        assert!(!patterns.may_contain(&dir("docs")));
        assert!(!patterns.may_contain(&dir("node_modules")));
    }

    #[test]
    fn test_may_contain_searches_double_star_and_braces_deeply() {
        assert!(patterns(&["packages/**"]).may_contain(&dir("packages/a/b/c")));
        assert!(patterns(&["{apps,libs/core}/*"]).may_contain(&dir("libs/core/x")));
    }

    #[test]
    fn test_rejects_patterns_outside_the_workspace() {
        for glob in ["../shared/*", "/abs/*", "packages/../../x"] {
            let error = WorkspacePatterns::parse(&[glob.to_string()]).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "invalid workspaces pattern \"{glob}\": patterns must stay inside the workspace"
                )
            );
        }
    }

    #[test]
    fn test_rejects_malformed_globs() {
        let error = WorkspacePatterns::parse(&["packages/[ui".to_string()]).unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("invalid workspaces pattern \"packages/[ui\": ")
        );
    }

    #[test]
    fn test_reads_npm_and_yarn_field_shapes() {
        assert_eq!(
            patterns_from_field(&json!(["apps/*", 3, "packages/*"])),
            Some(vec!["apps/*".to_string(), "packages/*".to_string()])
        );
        assert_eq!(
            patterns_from_field(&json!({ "packages": ["libs/*"], "nohoist": ["**/react"] })),
            Some(vec!["libs/*".to_string()])
        );
        assert_eq!(patterns_from_field(&json!("packages/*")), None);
        assert_eq!(patterns_from_field(&json!({ "nohoist": [] })), None);
    }
}
