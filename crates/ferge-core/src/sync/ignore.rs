//! Ignore patterns for syncing: lines as in `.gitignore`, a subset of it.
//!
//! - `*` and `?` match within one name, `**` any number of folders.
//! - A pattern without `/` applies to names at any depth (`*.tmp`).
//! - A pattern with `/` applies to paths from the synced folder
//!   (`build/out`, `/build`, `docs/**/*.pdf`).
//! - A `/` at the end applies to folders only (`node_modules/`).
//! - `#` starts a comment; blank lines are skipped.
//!
//! Negation (`!pattern`) is not supported: such lines are reported.

use crate::glob;

/// The parsed patterns, and the lines that could not be used.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IgnoreRules {
    patterns: Vec<Pattern>,
    /// Lines left out, with the reason.
    pub problems: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Pattern {
    /// The segments to match; for a pattern without `/`, one.
    segments: Vec<String>,
    /// Matched against the whole relative path, not any name.
    anchored: bool,
    folders_only: bool,
}

impl IgnoreRules {
    /// Parses `text`, one pattern per line.
    pub fn parse(text: &str) -> Self {
        let mut rules = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('!') {
                rules
                    .problems
                    .push(format!("“{line}”: negation (!) is not supported"));
                continue;
            }
            let (line, folders_only) = match line.strip_suffix('/') {
                Some(rest) => (rest, true),
                None => (line, false),
            };
            let anchored = line.contains('/');
            let segments: Vec<String> = line
                .trim_start_matches('/')
                .split('/')
                .filter(|segment| !segment.is_empty())
                .map(str::to_owned)
                .collect();
            if segments.is_empty() {
                rules.problems.push(format!("“{line}”: matches nothing"));
                continue;
            }
            rules.patterns.push(Pattern {
                segments,
                anchored,
                folders_only,
            });
        }
        rules
    }

    /// Whether the entry at `relative` (`a/b/name`, from the synced folder)
    /// is ignored; `folder` tells whether it is a folder.
    pub fn ignores(&self, relative: &str, folder: bool) -> bool {
        let segments: Vec<&str> = relative.split('/').filter(|s| !s.is_empty()).collect();
        let Some(name) = segments.last() else {
            return false;
        };
        self.patterns.iter().any(|pattern| {
            if pattern.folders_only && !folder {
                return false;
            }
            if pattern.anchored {
                matches_segments(&pattern.segments, &segments)
            } else {
                glob::matches(&pattern.segments[0], name, false)
            }
        })
    }

    /// Whether there are no patterns.
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }
}

/// Whether the path `segments` match the pattern `pattern`, where `**`
/// stands for any number of segments.
fn matches_segments(pattern: &[String], segments: &[&str]) -> bool {
    // Positions in the pattern reachable after each segment; small enough
    // to need no cleverness, and no recursion for hostile patterns.
    let mut states = vec![false; pattern.len() + 1];
    states[0] = true;
    // `**` at the start matches nothing too.
    close_over_globstars(pattern, &mut states);
    for segment in segments {
        let mut next = vec![false; pattern.len() + 1];
        for (index, reachable) in states.iter().enumerate() {
            if !reachable || index == pattern.len() {
                continue;
            }
            if pattern[index] == "**" {
                // It takes this segment and may take more.
                next[index] = true;
                next[index + 1] = true;
            } else if glob::matches(&pattern[index], segment, false) {
                next[index + 1] = true;
            }
        }
        close_over_globstars(pattern, &mut next);
        states = next;
    }
    states[pattern.len()]
}

/// Lets every reachable `**` also match no segment at all.
fn close_over_globstars(pattern: &[String], states: &mut [bool]) {
    for index in 0..pattern.len() {
        if states[index] && pattern[index] == "**" {
            states[index + 1] = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_at_any_depth() {
        let rules = IgnoreRules::parse("*.tmp\n# comment\n\n.DS_Store\nThumbs.db\n");
        assert!(rules.ignores("a.tmp", false));
        assert!(rules.ignores("deep/er/b.tmp", false));
        assert!(rules.ignores("x/.DS_Store", false));
        assert!(!rules.ignores("a.tmp.txt", false));
        assert!(!rules.ignores("tmp", false));
        assert_eq!(rules.problems, Vec::<String>::new());
    }

    #[test]
    fn paths_match_from_the_synced_folder() {
        let rules = IgnoreRules::parse("/build\ndocs/**/*.pdf\nsrc/gen/\n");
        assert!(rules.ignores("build", true));
        assert!(rules.ignores("build", false));
        assert!(!rules.ignores("sub/build", true), "anchored");
        assert!(
            rules.ignores("docs/a.pdf", false),
            "** matches no folder too"
        );
        assert!(rules.ignores("docs/x/y/a.pdf", false));
        assert!(!rules.ignores("other/docs/a.pdf", false));
        assert!(rules.ignores("src/gen", true));
        assert!(!rules.ignores("src/gen", false), "folders only");
    }

    #[test]
    fn folder_patterns_and_problems() {
        let rules = IgnoreRules::parse("node_modules/\n!keep.txt\n/\n**/cache/**\n");
        assert!(rules.ignores("node_modules", true));
        assert!(rules.ignores("a/b/node_modules", true));
        assert!(!rules.ignores("node_modules", false));
        assert!(rules.ignores("x/cache/y", false));
        assert_eq!(rules.problems.len(), 2, "{:?}", rules.problems);
        assert!(IgnoreRules::parse("").is_empty());
    }
}
