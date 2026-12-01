//! Turning what looks like a secret ([`Suspect`]) into one, on a terminal: for each value found, the user makes it a
//! secret (its value saved in the prompt backend, a prompt for it in `config.toml`, and `{{ NAME }}` put in its
//! place), ignores it in `[scan] ignore`, or skips it. The value is never shown, only its line with it as `***`.

use std::{
    io::{BufRead, Write},
    path::Path,
};

use super::{Finding, Fix, Ignore, Source, Suspect, fix};
use crate::{
    config::{Config, PromptPlace},
    context::Context,
};

/// What [`adopt`] left for the scan to report.
#[derive(Debug, Default)]
pub struct Adopted {
    /// The suspects skipped: still not secrets, and still a failure.
    pub left: Vec<Suspect>,
    /// Values made secrets in files `{{ NAME }}` could not go in: now found by name.
    pub unfixed: Vec<Finding>,
}

/// What the user chose for one value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Secret {
        name: String,
        place: PromptPlace,
        prompt: String,
    },
    Ignore,
    Skip,
}

/// Asks about each value `suspects` found (once for a value found in several places), and does what the user
/// chooses. `source` is what was scanned, for putting `{{ NAME }}` in a file (see [`fix`]).
pub fn adopt<R: BufRead, W: Write>(
    working_dir: &Path,
    source: Source,
    conf: &mut Config,
    ctx: &mut Context,
    suspects: Vec<Suspect>,
    reader: &mut R,
    writer: &mut W,
) -> anyhow::Result<Adopted> {
    let mut adopted = Adopted::default();
    for group in by_value(suspects) {
        let places = places(working_dir, conf, ctx, &group);
        let taken = |name: &str| conf.declares(name) || ctx.get_user_variable(name).is_some();
        match ask(&group, &places, taken, reader, writer)? {
            Answer::Skip => adopted.left.extend(group),
            Answer::Ignore => {
                for suspect in &group {
                    let entry = Ignore {
                        path: suspect.path.to_string_lossy().into_owned(),
                        pattern: Some(suspect.pattern.id.to_string()),
                    };
                    if !conf.scan.ignore.contains(&entry) {
                        writeln!(
                            writer,
                            "Ignoring {} in '{}' from now on ([scan] ignore in config.toml).",
                            suspect.pattern.id, entry.path
                        )?;
                        conf.scan.ignore.push(entry);
                    }
                }
                conf.save(working_dir)?;
            }
            Answer::Secret {
                name,
                place,
                prompt,
            } => {
                let Some(value) = group.first().map(|s| s.value.clone()) else {
                    continue;
                };
                ctx.store_secret(conf, &name, &value)?;
                conf.add_prompt(&place, &name, &prompt)?;
                conf.save(working_dir)?;
                writeln!(
                    writer,
                    "Saved `{name}` as a secret, asked for {}.",
                    describe_place(&place)
                )?;
                let findings: Vec<Finding> = group
                    .iter()
                    .map(|s| Finding {
                        path: s.path.clone(),
                        line: Some(s.line),
                        name: name.clone(),
                    })
                    .collect();
                let secrets = [(name.clone(), value)];
                let fixes = fix(working_dir, source, &findings, &secrets, |path| {
                    conf.variables_for(ctx, working_dir, path)
                })?;
                for one in fixes {
                    match one {
                        Fix::Fixed(path) => {
                            for finding in findings.iter().filter(|f| f.path == path) {
                                writeln!(writer, "{}", finding.describe_fix())?;
                            }
                        }
                        Fix::Left(path, reason) => {
                            writeln!(
                                writer,
                                "Can't put {{{{ {name} }}}} in '{}': it {reason}.",
                                path.display()
                            )?;
                            adopted
                                .unfixed
                                .extend(findings.iter().filter(|f| f.path == path).cloned());
                        }
                    }
                }
            }
        }
    }
    Ok(adopted)
}

/// `suspects` grouped by value, in the order each value is first found.
fn by_value(suspects: Vec<Suspect>) -> Vec<Vec<Suspect>> {
    let mut groups: Vec<Vec<Suspect>> = vec![];
    for suspect in suspects {
        match groups
            .iter_mut()
            .find(|g| g.first().is_some_and(|first| first.value == suspect.value))
        {
            Some(group) => group.push(suspect),
            None => groups.push(vec![suspect]),
        }
    }
    groups
}

/// Where a prompt for a value found in `group` can go: each package deploying one of its files, the active
/// profile, and every profile.
fn places(working_dir: &Path, conf: &Config, ctx: &Context, group: &[Suspect]) -> Vec<PromptPlace> {
    let mut places = vec![];
    for suspect in group {
        if let Some(pkg) = conf.package_of(working_dir, &suspect.path) {
            let place = PromptPlace::Package(pkg.name.clone());
            if !places.contains(&place) {
                places.push(place);
            }
        }
    }
    places.push(PromptPlace::Profile(ctx.profile.name.clone()));
    places.push(PromptPlace::Config);
    places
}

fn describe_place(place: &PromptPlace) -> String {
    match place {
        PromptPlace::Package(name) => format!("with package '{name}'"),
        PromptPlace::Profile(name) => format!("with profile '{name}'"),
        PromptPlace::Config => "in every profile".to_string(),
    }
}

/// Reads one answer, trimmed: `None` at the end of input.
fn read<R: BufRead>(reader: &mut R) -> anyhow::Result<Option<String>> {
    let mut answer = String::new();
    if reader.read_line(&mut answer)? == 0 {
        return Ok(None);
    }
    Ok(Some(answer.trim().to_string()))
}

/// Whether `name` can be a template variable: letters, digits and `_`, not starting with a digit.
fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Asks what to do with the value `group` found, until the answers are whole. `taken` says whether a name is in use
/// already. The end of input skips it.
pub fn ask<R: BufRead, W: Write>(
    group: &[Suspect],
    places: &[PromptPlace],
    taken: impl Fn(&str) -> bool,
    reader: &mut R,
    writer: &mut W,
) -> anyhow::Result<Answer> {
    let Some(first) = group.first() else {
        return Ok(Answer::Skip);
    };
    writeln!(writer, "Looks like {}:", first.pattern.label)?;
    for suspect in group {
        writeln!(
            writer,
            "  {}:{}: {}",
            suspect.path.display(),
            suspect.line,
            suspect.context
        )?;
    }
    let here = if group.len() > 1 {
        "these files"
    } else {
        "this file"
    };
    loop {
        write!(
            writer,
            "[m]ake it a secret / [i]gnore it in {here} / [s]kip? "
        )?;
        writer.flush()?;
        match read(reader)?.map(|a| a.to_ascii_lowercase()).as_deref() {
            None | Some("s" | "skip") => return Ok(Answer::Skip),
            Some("i" | "ignore") => return Ok(Answer::Ignore),
            Some("m" | "make") => break,
            Some(_) => {}
        }
    }

    let suggested = (1..)
        .map(|n| match n {
            1 => first.pattern.name.to_string(),
            n => format!("{}_{n}", first.pattern.name),
        })
        .find(|name| !taken(name))
        .unwrap_or_default();
    let name = loop {
        write!(writer, "Variable name [{suggested}]: ")?;
        writer.flush()?;
        let Some(answer) = read(reader)? else {
            return Ok(Answer::Skip);
        };
        let name = if answer.is_empty() {
            suggested.clone()
        } else {
            answer
        };
        if !is_identifier(&name) {
            writeln!(
                writer,
                "A name is letters, digits and _, not starting with a digit."
            )?;
        } else if taken(&name) {
            writeln!(writer, "`{name}` is in use already.")?;
        } else {
            break name;
        }
    };

    writeln!(writer, "Ask for it:")?;
    for (i, place) in places.iter().enumerate() {
        writeln!(writer, "  [{}] {}", i + 1, describe_place(place))?;
    }
    let place = loop {
        write!(writer, "Where [1]? ")?;
        writer.flush()?;
        let Some(answer) = read(reader)? else {
            return Ok(Answer::Skip);
        };
        let choice = if answer.is_empty() {
            Some(0)
        } else {
            answer.parse::<usize>().ok().and_then(|n| n.checked_sub(1))
        };
        if let Some(place) = choice.and_then(|i| places.get(i)) {
            break place.clone();
        }
    };

    let default_prompt = format!("Value of {name}");
    write!(writer, "Prompt [{default_prompt}]: ")?;
    writer.flush()?;
    let Some(prompt) = read(reader)? else {
        return Ok(Answer::Skip);
    };
    let prompt = if prompt.is_empty() {
        default_prompt
    } else {
        prompt
    };
    Ok(Answer::Secret {
        name,
        place,
        prompt,
    })
}
