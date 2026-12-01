//! Common secret formats, for the secrets `dotr` doesn't know yet: a token or key written into a file before anyone
//! made it a variable. Each match is a [`Suspect`] that `dotr scan` fails on, until it becomes a secret (`--fix`
//! on a terminal, or after `dotr import`), is listed in `[scan] ignore`, or is taken out.

use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex::Regex;
use serde::{Deserialize, Serialize};

/// A secret format: what it is, the variable name to suggest for it, and a regex whose `value` group is the secret.
pub struct Pattern {
    /// What `[scan] ignore` names it by.
    pub id: &'static str,
    /// What it is, for the user: `a GitHub token`.
    pub label: &'static str,
    /// The variable name offered when it becomes a secret.
    pub name: &'static str,
    regex: &'static str,
    /// A value the regex matches is a suspect only when this holds: the vendor formats always, a generic
    /// `password = ...` only when the value looks like one ([`looks_random`]).
    check: fn(&str) -> bool,
}

impl Pattern {
    /// The regex, as written.
    #[cfg(test)]
    pub fn regex_source(&self) -> &'static str {
        self.regex
    }
}

const fn always(_: &str) -> bool {
    true
}

/// Earlier patterns win a stretch of text two of them match (an Anthropic key is not also an OpenAI one).
pub const PATTERNS: &[Pattern] = &[
    Pattern {
        id: "private-key",
        label: "a private key",
        name: "PRIVATE_KEY",
        regex: r"(?P<value>-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----[\s\S]*?-----END (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----)",
        check: always,
    },
    Pattern {
        id: "aws-access-key",
        label: "an AWS access key ID",
        name: "AWS_ACCESS_KEY_ID",
        regex: r"\b(?P<value>(?:AKIA|ASIA|ABIA|ACCA)[0-9A-Z]{16})\b",
        check: always,
    },
    Pattern {
        id: "github-token",
        label: "a GitHub token",
        name: "GITHUB_TOKEN",
        regex: r"\b(?P<value>(?:gh[pousr]_[A-Za-z0-9]{36,255}|github_pat_[A-Za-z0-9_]{22,255}))\b",
        check: always,
    },
    Pattern {
        id: "gitlab-token",
        label: "a GitLab token",
        name: "GITLAB_TOKEN",
        regex: r"\b(?P<value>glpat-[A-Za-z0-9_-]{20,})",
        check: always,
    },
    Pattern {
        id: "slack-token",
        label: "a Slack token",
        name: "SLACK_TOKEN",
        regex: r"\b(?P<value>xox[abposr]-[A-Za-z0-9-]{10,})",
        check: always,
    },
    Pattern {
        id: "stripe-key",
        label: "a Stripe secret key",
        name: "STRIPE_SECRET_KEY",
        regex: r"\b(?P<value>(?:sk|rk)_live_[A-Za-z0-9]{20,})",
        check: always,
    },
    Pattern {
        id: "google-api-key",
        label: "a Google API key",
        name: "GOOGLE_API_KEY",
        regex: r"\b(?P<value>AIza[0-9A-Za-z_-]{35})",
        check: always,
    },
    Pattern {
        id: "anthropic-key",
        label: "an Anthropic API key",
        name: "ANTHROPIC_API_KEY",
        regex: r"\b(?P<value>sk-ant-[A-Za-z0-9_-]{20,})",
        check: always,
    },
    Pattern {
        id: "openai-key",
        label: "an OpenAI API key",
        name: "OPENAI_API_KEY",
        regex: r"\b(?P<value>sk-(?:proj-|svcacct-|admin-)?[A-Za-z0-9_-]{20,})",
        check: always,
    },
    Pattern {
        id: "npm-token",
        label: "an npm token",
        name: "NPM_TOKEN",
        regex: r"\b(?P<value>npm_[A-Za-z0-9]{36})\b",
        check: always,
    },
    Pattern {
        id: "generic-secret",
        label: "a password or token",
        name: "SECRET",
        // A key naming a secret, `=` or `:`, then a value up to a quote, space, separator or the line's end: never a
        // `{{ variable }}`, a `$ENV` or a call, whose characters stop it short of the end, so the whole doesn't match.
        regex: r#"(?i)[\w.-]*(?:password|passwd|secret|token|api[_-]?key|access[_-]?key|private[_-]?key)[\w.-]*["']?[ \t]*[:=][ \t]*["']?(?P<value>[^\s"'`#;,(){}<>$\\]{8,})(?:["'\s,;#]|$)"#,
        check: looks_random,
    },
];

/// Whether a value after `password =` and the like looks like a secret, not a setting: no path, at least two of
/// lower case, upper case and digits, and not an `ALL_CAPS` name (a prompt's own variable, say).
fn looks_random(value: &str) -> bool {
    if value.starts_with(['/', '~', '.']) || value.contains("://") {
        return false;
    }
    let all_caps_name = value
        .chars()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    let kinds = [
        value.chars().any(char::is_lowercase),
        value.chars().any(char::is_uppercase),
        value.chars().any(|c| c.is_ascii_digit()),
    ];
    !all_caps_name && kinds.iter().filter(|k| **k).count() >= 2
}

static COMPILED: LazyLock<Vec<(&'static Pattern, Regex)>> = LazyLock::new(|| {
    // Every pattern compiles (`every_pattern_compiles`); one that didn't would only find nothing.
    PATTERNS
        .iter()
        .filter_map(|p| Regex::new(p.regex).ok().map(|r| (p, r)))
        .collect()
});

/// What looks like a secret in a file: never printed with its value.
#[derive(Clone, PartialEq, Eq)]
pub struct Suspect {
    /// The file, relative to the repository.
    pub path: PathBuf,
    /// The 1-based line it starts on.
    pub line: usize,
    pub pattern: &'static Pattern,
    /// The secret itself, to store and to replace with `{{ NAME }}`. Never printed.
    pub value: String,
    /// Its line, with the value as `***` (and cut short), to show where it is.
    pub context: String,
}

impl PartialEq for Pattern {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for Pattern {}

/// Without the value, so a log or a failed test never shows it.
impl std::fmt::Debug for Suspect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Suspect")
            .field("path", &self.path)
            .field("line", &self.line)
            .field("pattern", &self.pattern.id)
            .finish_non_exhaustive()
    }
}

impl Suspect {
    /// `path:line: looks like a GitHub token (github-token)`, never the value.
    pub fn describe(&self) -> String {
        format!(
            "{}:{}: looks like {} ({})",
            self.path.display(),
            self.line,
            self.pattern.label,
            self.pattern.id
        )
    }
}

/// Every stretch of `text` (the file at `path`) that matches a [`PATTERNS`] format, but those whose value is a known
/// secret's (reported by name instead) or holds one.
pub fn find(path: &Path, text: &str, known: &[(String, String)]) -> Vec<Suspect> {
    let mut taken: Vec<std::ops::Range<usize>> = vec![];
    let mut suspects = vec![];
    for (pattern, regex) in COMPILED.iter() {
        for caps in regex.captures_iter(text) {
            let Some(value) = caps.name("value") else {
                continue;
            };
            let range = value.range();
            if taken
                .iter()
                .any(|t| t.start < range.end && range.start < t.end)
            {
                continue;
            }
            let value = value.as_str();
            let is_known = known
                .iter()
                .any(|(_, secret)| !secret.is_empty() && value.contains(secret.as_str()));
            if is_known || !(pattern.check)(value) {
                continue;
            }
            taken.push(range.clone());
            suspects.push(Suspect {
                path: path.to_path_buf(),
                line: text[..range.start].matches('\n').count() + 1,
                pattern,
                value: value.to_string(),
                context: masked_line(text, range),
            });
        }
    }
    suspects.sort_by_key(|s| s.line);
    suspects
}

/// The line `range` starts on, with what of `range` is on it as `***`: up to [`CONTEXT_CHARS`] characters on each
/// side of it.
fn masked_line(text: &str, range: std::ops::Range<usize>) -> String {
    let start = text[..range.start].rfind('\n').map_or(0, |i| i + 1);
    let end = text[range.start..]
        .find('\n')
        .map_or(text.len(), |i| range.start + i);
    let before: Vec<char> = text[start..range.start].trim_start().chars().collect();
    let before = match before.len().checked_sub(CONTEXT_CHARS) {
        Some(cut) if cut > 0 => format!("...{}", before[cut..].iter().collect::<String>()),
        _ => before.iter().collect(),
    };
    let after = text.get(range.end..end).unwrap_or("").trim_end();
    let after = match after.char_indices().nth(CONTEXT_CHARS) {
        Some((at, _)) => format!("{}...", &after[..at]),
        None => after.to_string(),
    };
    format!("{before}***{after}")
}

/// How much of a line [`masked_line`] keeps on each side of the value.
const CONTEXT_CHARS: usize = 60;

/// A `[scan] ignore` entry in `config.toml`: the files (a glob, relative to the repository) where `pattern` (an
/// [`Pattern::id`], or every one when unset) is not a secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ignore {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
}

impl Ignore {
    pub fn covers(&self, suspect: &Suspect) -> bool {
        self.pattern
            .as_deref()
            .is_none_or(|id| id == suspect.pattern.id)
            && glob_match::glob_match(&self.path, &suspect.path.to_string_lossy())
    }
}
