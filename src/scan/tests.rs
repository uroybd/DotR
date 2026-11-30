use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use toml::Table;

use super::{Finding, Fix, Source, fix, scan};

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dotr-scan-{}", crate::utils::unique_suffix()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &PathBuf, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?} failed");
}

fn secrets() -> Vec<(String, String)> {
    vec![
        ("TOKEN".into(), "tok-123456".into()),
        ("PASS".into(), "hunter22".into()),
    ]
}

fn found(path: &str, line: Option<usize>, name: &str) -> Finding {
    Finding {
        path: path.into(),
        line,
        name: name.into(),
    }
}

#[test]
fn finds_every_secret_with_its_line_outside_git() {
    let dir = temp_dir();
    fs::write(dir.join("clean.conf"), "a = {{ TOKEN }}\n").unwrap();
    fs::write(
        dir.join("leaky.conf"),
        "a = 1\ntoken = tok-123456\npass = hunter22\n",
    )
    .unwrap();
    fs::write(dir.join("blob.bin"), b"\x00\xfftok-123456").unwrap();
    fs::write(dir.join(".uservariables.toml"), "TOKEN = \"tok-123456\"\n").unwrap();
    fs::create_dir_all(dir.join("deployed")).unwrap();
    fs::write(dir.join("deployed/copy"), "tok-123456").unwrap();

    let (mut findings, files) = scan(&dir, Source::Repository, &secrets()).unwrap();
    findings.sort_by(|a, b| (&a.path, &a.name).cmp(&(&b.path, &b.name)));

    assert_eq!(
        files, 3,
        ".uservariables.toml and deployed are not looked in"
    );
    assert_eq!(
        findings,
        vec![
            found("blob.bin", None, "TOKEN"),
            found("leaky.conf", Some(3), "PASS"),
            found("leaky.conf", Some(2), "TOKEN"),
        ]
    );
    assert_eq!(
        findings[1].describe(),
        "leaky.conf:3: holds the value of the secret `PASS`"
    );
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn in_git_looks_at_what_it_would_commit() {
    let dir = temp_dir();
    git(&dir, &["init", "-q"]);
    fs::write(dir.join(".gitignore"), "ignored.conf\n").unwrap();
    fs::write(dir.join("ignored.conf"), "tok-123456").unwrap();
    fs::write(dir.join("untracked.conf"), "tok-123456").unwrap();

    let (findings, _) = scan(&dir, Source::Repository, &secrets()).unwrap();

    assert_eq!(findings, vec![found("untracked.conf", Some(1), "TOKEN")]);
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn staged_looks_at_the_index_not_the_working_tree() {
    let dir = temp_dir();
    git(&dir, &["init", "-q"]);
    fs::write(dir.join("a.conf"), "token = tok-123456\n").unwrap();
    fs::write(dir.join("b.conf"), "pass = hunter22\n").unwrap();
    git(&dir, &["add", "a.conf"]);
    // Fixed in the working tree but not restaged: the commit would still hold the value.
    fs::write(dir.join("a.conf"), "token = {{ TOKEN }}\n").unwrap();

    let (findings, files) = scan(&dir, Source::Staged, &secrets()).unwrap();

    assert_eq!(files, 1, "b.conf is not staged");
    assert_eq!(findings, vec![found("a.conf", Some(1), "TOKEN")]);

    git(&dir, &["add", "a.conf"]);
    let (findings, _) = scan(&dir, Source::Staged, &secrets()).unwrap();
    assert!(findings.is_empty(), "restaged without the value");
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn staged_outside_git_is_an_error() {
    let dir = temp_dir();
    assert!(scan(&dir, Source::Staged, &secrets()).is_err());
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn staged_works_from_a_folder_inside_a_bigger_repository() {
    let root = temp_dir();
    git(&root, &["init", "-q"]);
    let dir = root.join("dotfiles");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("a.conf"), "x\ntoken = tok-123456\n").unwrap();
    fs::write(root.join("outside.conf"), "tok-123456").unwrap();
    git(&root, &["add", "."]);

    let (findings, files) = scan(&dir, Source::Staged, &secrets()).unwrap();

    assert_eq!(files, 1, "only what is under the dotfiles folder");
    assert_eq!(findings, vec![found("a.conf", Some(2), "TOKEN")]);
    fs::remove_dir_all(&root).ok();
}

#[test]
fn staged_handles_names_with_spaces_and_non_ascii() {
    let dir = temp_dir();
    git(&dir, &["init", "-q"]);
    fs::write(dir.join("my file ü.conf"), "token = tok-123456\n").unwrap();
    fs::write(dir.join("gone.conf"), "x\n").unwrap();
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "c"]);
    // Staged for deletion: nothing of it goes into the commit, so there is nothing to look in.
    git(&dir, &["rm", "-q", "gone.conf"]);
    fs::write(dir.join("my file ü.conf"), "token = tok-123456\nmore\n").unwrap();
    git(&dir, &["add", "my file ü.conf"]);

    let (findings, files) = scan(&dir, Source::Staged, &secrets()).unwrap();

    assert_eq!(files, 1);
    assert_eq!(findings, vec![found("my file ü.conf", Some(1), "TOKEN")]);
    fs::remove_dir_all(&dir).ok();
}

/// The variables every file sees in these tests: the secrets' values and a `COLOR`.
fn variables() -> Table {
    let mut vars: Table = secrets()
        .into_iter()
        .map(|(name, value)| (name, toml::Value::String(value)))
        .collect();
    vars.insert("COLOR".into(), toml::Value::String("red".into()));
    vars
}

fn scan_and_fix(dir: &Path, source: Source) -> Vec<Fix> {
    let (findings, _) = scan(dir, source, &secrets()).unwrap();
    fix(dir, source, &findings, &secrets(), |_| Some(variables())).unwrap()
}

#[test]
fn fix_templates_text_and_leaves_what_it_cannot() {
    let dir = temp_dir();
    fs::write(
        dir.join("a.conf"),
        "color = {{ COLOR }}\ntoken = tok-123456\npass = hunter22 tok-123456\n",
    )
    .unwrap();
    fs::write(dir.join("blob.bin"), b"\x00\xfftok-123456").unwrap();
    fs::write(
        dir.join("tag.conf"),
        "{% if TOKEN == \"tok-123456\" %}x{% endif %}\n",
    )
    .unwrap();

    let fixes = scan_and_fix(&dir, Source::Repository);

    assert_eq!(
        fixes,
        vec![
            Fix::Fixed("a.conf".into()),
            Fix::Left("blob.bin".into(), "is binary"),
            Fix::Left(
                "tag.conf".into(),
                "would not render the same with {{ NAME }} in the value's place (is it inside a template tag?)"
            ),
        ]
    );
    assert_eq!(
        fs::read_to_string(dir.join("a.conf")).unwrap(),
        "color = {{ COLOR }}\ntoken = {{ TOKEN }}\npass = {{ PASS }} {{ TOKEN }}\n"
    );
    assert_eq!(
        fs::read_to_string(dir.join("tag.conf")).unwrap(),
        "{% if TOKEN == \"tok-123456\" %}x{% endif %}\n",
        "left as it was"
    );
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn fix_replaces_a_value_holding_another_whole() {
    let dir = temp_dir();
    let secrets = vec![
        ("SHORT".to_string(), "abcd".to_string()),
        ("LONG".to_string(), "abcdefgh".to_string()),
    ];
    fs::write(dir.join("a.conf"), "x = abcdefgh\ny = abcd\n").unwrap();
    let vars: Table = secrets
        .iter()
        .map(|(n, v)| (n.clone(), toml::Value::String(v.clone())))
        .collect();

    let (findings, _) = scan(&dir, Source::Repository, &secrets).unwrap();
    let fixes = fix(&dir, Source::Repository, &findings, &secrets, |_| {
        Some(vars.clone())
    })
    .unwrap();

    assert_eq!(fixes, vec![Fix::Fixed("a.conf".into())]);
    assert_eq!(
        fs::read_to_string(dir.join("a.conf")).unwrap(),
        "x = {{ LONG }}\ny = {{ SHORT }}\n"
    );
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn fix_leaves_a_file_in_no_package() {
    let dir = temp_dir();
    fs::write(dir.join("a.conf"), "tok-123456\n").unwrap();

    let (findings, _) = scan(&dir, Source::Repository, &secrets()).unwrap();
    let fixes = fix(&dir, Source::Repository, &findings, &secrets(), |_| None).unwrap();

    assert!(matches!(&fixes[..], [Fix::Left(_, reason)] if reason.contains("no package")));
    assert_eq!(
        fs::read_to_string(dir.join("a.conf")).unwrap(),
        "tok-123456\n"
    );
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn fix_leaves_a_file_that_does_not_compile() {
    let dir = temp_dir();
    fs::write(dir.join("a.conf"), "{{ UNKNOWN }} tok-123456\n").unwrap();

    let fixes = scan_and_fix(&dir, Source::Repository);

    assert!(matches!(&fixes[..], [Fix::Left(_, reason)] if reason.contains("does not compile")));
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn fix_staged_restages_and_leaves_a_file_with_unstaged_changes() {
    let dir = temp_dir();
    git(&dir, &["init", "-q"]);
    fs::write(dir.join("a.conf"), "token = tok-123456\n").unwrap();
    fs::write(dir.join("b.conf"), "pass = hunter22\n").unwrap();
    git(&dir, &["add", "."]);
    fs::write(dir.join("b.conf"), "pass = hunter22\nmore\n").unwrap();

    let fixes = scan_and_fix(&dir, Source::Staged);

    assert_eq!(
        fixes,
        vec![
            Fix::Fixed("a.conf".into()),
            Fix::Left(
                "b.conf".into(),
                "has changes that are not staged; fix it in the file and stage it again"
            ),
        ]
    );
    let (findings, _) = scan(&dir, Source::Staged, &secrets()).unwrap();
    assert_eq!(
        findings,
        vec![found("b.conf", Some(1), "PASS")],
        "a.conf is fixed in the index too"
    );
    assert_eq!(
        fs::read_to_string(dir.join("b.conf")).unwrap(),
        "pass = hunter22\nmore\n",
        "nothing unstaged is touched"
    );
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn fix_staged_leaves_a_file_gone_from_the_working_tree() {
    let dir = temp_dir();
    git(&dir, &["init", "-q"]);
    fs::write(dir.join("a.conf"), "tok-123456\n").unwrap();
    git(&dir, &["add", "."]);
    fs::remove_file(dir.join("a.conf")).unwrap();

    let fixes = scan_and_fix(&dir, Source::Staged);

    assert!(matches!(&fixes[..], [Fix::Left(_, reason)] if reason.contains("no longer")));
    fs::remove_dir_all(&dir).ok();
}
