//! `dotr scan`: looking for secret values in what the repository holds, or in what is staged for commit, so a
//! pre-commit hook can stop one before it reaches git history. A secret is what `update` keeps out of the
//! repository (`Context::secrets`); only its name is ever reported, never its value. With `--fix`, a value in a
//! file `dotr` compiles as a template is put back as `{{ NAME }}` when that renders the file the same.
//!
//! It also looks for secrets `dotr` doesn't know yet, in common formats ([`patterns`]): each is a [`Suspect`] until
//! it becomes a secret ([`adopt`]), is ignored in `[scan] ignore`, or is taken out.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::Command,
};

use toml::Table;

use crate::{
    context::USERVARIABLES_FILE,
    package::find_secrets,
    utils::{as_text, compile_string},
};

pub mod adopt;
pub mod patterns;
#[cfg(test)]
mod tests;

pub use patterns::{Ignore, Suspect};

/// Which files to look in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// What is staged for commit: the git index, not the working tree, since that is what the commit will hold.
    Staged,
    /// The files in the repository: in git, every file it tracks or would add (not ignored); elsewhere, every file
    /// under it except `.git`, the `deployed` staging folder and `.uservariables.toml`.
    Repository,
}

/// A secret found in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// The file, relative to the repository.
    pub path: PathBuf,
    /// The 1-based line it is first on, when the file is text.
    pub line: Option<usize>,
    /// The variable whose value it is.
    pub name: String,
}

impl Finding {
    /// `path:line: holds the value of the secret `NAME``, never the value.
    pub fn describe(&self) -> String {
        format!(
            "{}: holds the value of the secret `{}`",
            self.place(),
            self.name
        )
    }

    /// `path:line: put {{ NAME }} in place of the secret's value`, once `--fix` did.
    pub fn describe_fix(&self) -> String {
        format!(
            "{}: put {{{{ {} }}}} in place of the secret's value",
            self.place(),
            self.name
        )
    }

    fn place(&self) -> String {
        self.line.map_or_else(
            || self.path.display().to_string(),
            |line| format!("{}:{line}", self.path.display()),
        )
    }
}

/// What a scan found, and in how many files.
#[derive(Debug, Default)]
pub struct Scanned {
    /// Known secrets' values.
    pub findings: Vec<Finding>,
    /// What looks like a secret not known yet, but those `ignore` covers.
    pub suspects: Vec<Suspect>,
    pub files: usize,
}

/// Looks for every secret's value, and for what looks like a secret not known yet, in the files `source` names,
/// under the repository at `working_dir`. A suspect `ignore` covers is left out.
pub fn scan(
    working_dir: &Path,
    source: Source,
    secrets: &[(String, String)],
    ignore: &[Ignore],
) -> anyhow::Result<Scanned> {
    let files = match source {
        Source::Staged => staged_files(working_dir)?,
        Source::Repository if is_git_repository(working_dir) => git_files(working_dir)?,
        Source::Repository => walked_files(working_dir)?,
    };
    scan_files(working_dir, source, &files, secrets, ignore)
}

/// [`scan`] over the files under `dir` (a file or folder, relative to `working_dir`): what a package just imported
/// holds.
pub fn scan_under(
    working_dir: &Path,
    dir: &Path,
    secrets: &[(String, String)],
    ignore: &[Ignore],
) -> anyhow::Result<Scanned> {
    let mut files = vec![];
    for entry in walkdir::WalkDir::new(working_dir.join(dir)) {
        let entry = entry?;
        if entry.file_type().is_file() {
            files.push(entry.path().strip_prefix(working_dir)?.to_path_buf());
        }
    }
    scan_files(working_dir, Source::Repository, &files, secrets, ignore)
}

fn scan_files(
    working_dir: &Path,
    source: Source,
    files: &[PathBuf],
    secrets: &[(String, String)],
    ignore: &[Ignore],
) -> anyhow::Result<Scanned> {
    let mut scanned = Scanned {
        files: files.len(),
        ..Scanned::default()
    };
    for path in files {
        let bytes = match source {
            Source::Staged => staged(working_dir, path)?,
            Source::Repository => std::fs::read(working_dir.join(path))?,
        };
        scanned.findings.extend(
            find_secrets(&bytes, secrets)
                .into_iter()
                .map(|(name, line)| Finding {
                    path: path.clone(),
                    line,
                    name: name.to_string(),
                }),
        );
        if let Some(text) = as_text(&bytes) {
            scanned.suspects.extend(
                patterns::find(path, text, secrets)
                    .into_iter()
                    .filter(|s| !ignore.iter().any(|i| i.covers(s))),
            );
        }
    }
    Ok(scanned)
}

/// What `--fix` did with one file holding a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fix {
    /// Every secret's value in it is now `{{ NAME }}` (and, for `--staged`, the file is staged again).
    Fixed(PathBuf),
    /// Left as it was, and why.
    Left(PathBuf, &'static str),
}

/// Puts `{{ NAME }}` in place of each secret's value in the files `findings` name, wherever that is safe: the file
/// is text, belongs to a package (`variables` gives the variables its templates see, `None` outside every package,
/// whose files are copied as they are and never compiled), and renders exactly as before with those variables. With
/// [`Source::Staged`] a file is fixed only when its working copy is what is staged, and is staged again after, so
/// nothing unstaged slips into the commit. A file not fixed is left untouched, with the reason.
pub fn fix(
    working_dir: &Path,
    source: Source,
    findings: &[Finding],
    secrets: &[(String, String)],
    variables: impl Fn(&Path) -> Option<Table>,
) -> anyhow::Result<Vec<Fix>> {
    let files: BTreeSet<&Path> = findings.iter().map(|f| f.path.as_path()).collect();
    let mut fixes = vec![];
    for path in files {
        let names: BTreeSet<&str> = findings
            .iter()
            .filter(|f| f.path == path)
            .map(|f| f.name.as_str())
            .collect();
        let found: Vec<&(String, String)> = secrets
            .iter()
            .filter(|(name, _)| names.contains(name.as_str()))
            .collect();
        fixes.push(
            match fix_file(working_dir, source, path, &found, secrets, &variables)? {
                None => Fix::Fixed(path.to_path_buf()),
                Some(reason) => Fix::Left(path.to_path_buf(), reason),
            },
        );
    }
    Ok(fixes)
}

/// Fixes one file (see [`fix`]): `None` when it did, or why it did not.
fn fix_file(
    working_dir: &Path,
    source: Source,
    path: &Path,
    found: &[&(String, String)],
    secrets: &[(String, String)],
    variables: impl Fn(&Path) -> Option<Table>,
) -> anyhow::Result<Option<&'static str>> {
    let full = working_dir.join(path);
    if !full.is_file() {
        return Ok(Some("is staged but no longer in the working tree"));
    }
    let bytes = std::fs::read(&full)?;
    if source == Source::Staged && staged(working_dir, path)? != bytes {
        return Ok(Some(
            "has changes that are not staged; fix it in the file and stage it again",
        ));
    }
    let Some(text) = as_text(&bytes) else {
        return Ok(Some("is binary"));
    };
    let Some(vars) = variables(path) else {
        return Ok(Some(
            "is in no package, so dotr copies it as it is and would not fill in a {{ NAME }}",
        ));
    };
    let Ok(rendered) = compile_string(text, &vars) else {
        return Ok(Some(
            "does not compile as a template with this profile's variables",
        ));
    };
    // Longest value first, so a value holding another is replaced whole.
    let mut found = found.to_vec();
    found.sort_by_key(|(_, value)| std::cmp::Reverse(value.len()));
    let mut fixed = text.to_string();
    for (name, value) in found {
        fixed = fixed.replace(value.as_str(), &format!("{{{{ {name} }}}}"));
    }
    let renders_same = compile_string(&fixed, &vars).is_ok_and(|r| r == rendered);
    if !renders_same || !find_secrets(fixed.as_bytes(), secrets).is_empty() {
        return Ok(Some(
            "would not render the same with {{ NAME }} in the value's place (is it inside a template tag?)",
        ));
    }
    std::fs::write(&full, fixed)?;
    if source == Source::Staged {
        let path = path.to_string_lossy();
        git(working_dir, &["add", "--", &path])?;
    }
    Ok(None)
}

/// The staged content of `path`, relative to `working_dir`.
fn staged(working_dir: &Path, path: &Path) -> anyhow::Result<Vec<u8>> {
    git(working_dir, &["show", &format!(":./{}", path.display())])
}

/// Runs git in `working_dir` and returns what it printed, or its error.
fn git(working_dir: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(working_dir)
        .args(args)
        .output()
        .map_err(|e| anyhow::anyhow!("Failed to run git: {e}"))?;
    if !output.status.success() {
        anyhow::bail!(
            "`git {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn is_git_repository(working_dir: &Path) -> bool {
    git(working_dir, &["rev-parse", "--is-inside-work-tree"]).is_ok()
}

/// The NUL-separated paths git printed.
fn paths(listing: &[u8]) -> Vec<PathBuf> {
    listing
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| PathBuf::from(String::from_utf8_lossy(p).into_owned()))
        .collect()
}

/// Files staged for commit with content (added, copied, modified or renamed; a deletion holds nothing).
fn staged_files(working_dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let listing = git(
        working_dir,
        &[
            "diff",
            "--cached",
            "--name-only",
            "-z",
            "--diff-filter=ACMR",
            "--relative",
        ],
    )?;
    Ok(paths(&listing))
}

/// Files git tracks or would add (untracked and not ignored) that are there to read.
fn git_files(working_dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let listing = git(
        working_dir,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    )?;
    Ok(paths(&listing)
        .into_iter()
        .filter(|p| working_dir.join(p).is_file())
        .collect())
}

/// Every file under `working_dir` but `.git`, `deployed` and `.uservariables.toml`, for a repository not in git.
fn walked_files(working_dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let skip = |p: &Path| {
        p.starts_with(".git") || p.starts_with("deployed") || p == Path::new(USERVARIABLES_FILE)
    };
    let mut files = vec![];
    for entry in walkdir::WalkDir::new(working_dir)
        .into_iter()
        .filter_entry(|e| {
            e.path()
                .strip_prefix(working_dir)
                .map_or(true, |rel| !skip(rel))
        })
    {
        let entry = entry?;
        if entry.file_type().is_file() {
            files.push(entry.path().strip_prefix(working_dir)?.to_path_buf());
        }
    }
    Ok(files)
}
