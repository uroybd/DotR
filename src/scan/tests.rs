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

    let scanned = scan(&dir, Source::Repository, &secrets(), &[]).unwrap();
    let files = scanned.files;
    let mut findings = scanned.findings;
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

    let findings = scan(&dir, Source::Repository, &secrets(), &[])
        .unwrap()
        .findings;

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

    let scanned = scan(&dir, Source::Staged, &secrets(), &[]).unwrap();
    let files = scanned.files;
    let findings = scanned.findings;

    assert_eq!(files, 1, "b.conf is not staged");
    assert_eq!(findings, vec![found("a.conf", Some(1), "TOKEN")]);

    git(&dir, &["add", "a.conf"]);
    let findings = scan(&dir, Source::Staged, &secrets(), &[])
        .unwrap()
        .findings;
    assert!(findings.is_empty(), "restaged without the value");
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn staged_outside_git_is_an_error() {
    let dir = temp_dir();
    assert!(scan(&dir, Source::Staged, &secrets(), &[]).is_err());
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

    let scanned = scan(&dir, Source::Staged, &secrets(), &[]).unwrap();
    let files = scanned.files;
    let findings = scanned.findings;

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

    let scanned = scan(&dir, Source::Staged, &secrets(), &[]).unwrap();
    let files = scanned.files;
    let findings = scanned.findings;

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
    let findings = scan(dir, source, &secrets(), &[]).unwrap().findings;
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

    let findings = scan(&dir, Source::Repository, &secrets, &[])
        .unwrap()
        .findings;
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

    let findings = scan(&dir, Source::Repository, &secrets(), &[])
        .unwrap()
        .findings;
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
    let findings = scan(&dir, Source::Staged, &secrets(), &[])
        .unwrap()
        .findings;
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

// Common secret formats. Each fake secret is put together at run time, so this file never holds one a secret scanner
// (GitHub's push protection, say) would stop.

mod formats {
    use std::{fs, path::Path};

    use super::{git, temp_dir};
    use crate::scan::{
        Ignore, Source,
        adopt::{Answer, adopt, ask},
        patterns::{PATTERNS, find},
        scan,
    };
    use crate::{
        config::{Config, PromptPlace},
        context::Context,
    };

    fn github() -> String {
        format!("ghp_{}", "aB3".repeat(12))
    }

    fn aws() -> String {
        format!("AKIA{}", "Q7ZX".repeat(4))
    }

    fn anthropic() -> String {
        format!("sk-ant-{}", "x9Y".repeat(10))
    }

    fn private_key() -> String {
        let kind = "RSA PRIVATE KEY";
        format!(
            "-----BEGIN {kind}-----\nMIIB{}\n-----END {kind}-----",
            "q".repeat(40)
        )
    }

    fn ids(text: &str) -> Vec<(&'static str, usize)> {
        find(Path::new("f"), text, &[])
            .iter()
            .map(|s| (s.pattern.id, s.line))
            .collect()
    }

    #[test]
    fn every_pattern_compiles() {
        for p in PATTERNS {
            assert!(regex::Regex::new(p.regex_source()).is_ok(), "{}", p.id);
        }
    }

    #[test]
    fn the_schema_lists_every_pattern() {
        let schema: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/schema/config.schema.json"
            ))
            .unwrap(),
        )
        .unwrap();
        let listed = &schema["properties"]["scan"]["properties"]["ignore"]["items"]["properties"]["pattern"]
            ["enum"];
        let ids: Vec<&str> = PATTERNS.iter().map(|p| p.id).collect();
        assert_eq!(listed, &serde_json::json!(ids));
    }

    #[test]
    fn finds_each_vendor_format_on_its_line() {
        let text = format!(
            "a = 1\ngh = {}\naws_id={}\nkey: \"{}\"\n{}\n",
            github(),
            aws(),
            anthropic(),
            private_key()
        );
        assert_eq!(
            ids(&text),
            vec![
                ("github-token", 2),
                ("aws-access-key", 3),
                ("anthropic-key", 4),
                ("private-key", 5),
            ],
            "an Anthropic key is not an OpenAI one too"
        );
    }

    #[test]
    fn a_generic_assignment_is_a_suspect_only_when_its_value_looks_like_one() {
        let flagged =
            "password = \"Hunter22x\"\nclient_secret: s3cr3tValue\n\"apiKey\": \"Ab12Cd34Ef\"\n";
        assert_eq!(
            ids(flagged),
            vec![
                ("generic-secret", 1),
                ("generic-secret", 2),
                ("generic-secret", 3)
            ]
        );
        let settings = "token = \"{{ TOKEN }}\"\nsecret = $SECRET_VALUE1\napi_key = os.getenv(\"KEY1\")\n\
TW_ENCRYPTION_SECRET = \"TW_ENCRYPTION_SECRET\"\ntoken_file = ~/.config/Token1\npassword_store = keychain\n\
secret_url = https://example.com/A1\npassword = short1\n";
        assert_eq!(ids(settings), vec![], "settings, not secrets");
    }

    #[test]
    fn a_known_secret_is_not_a_suspect_too() {
        let token = github();
        let known = vec![("GH".to_string(), token.clone())];
        assert!(find(Path::new("f"), &format!("gh = {token}\n"), &known).is_empty());
    }

    #[test]
    fn a_suspect_never_shows_its_value() {
        let token = github();
        let found = find(
            Path::new("dir/f.conf"),
            &format!("x = 1\ngh = {token} # mine\n"),
            &[],
        );
        let [suspect] = found.as_slice() else {
            panic!("one suspect: {found:?}");
        };
        assert_eq!(suspect.context, "gh = *** # mine");
        assert_eq!(
            suspect.describe(),
            "dir/f.conf:2: looks like a GitHub token (github-token)"
        );
        assert!(!format!("{suspect:?}").contains(&token), "{suspect:?}");
        assert!(!suspect.describe().contains(&token));
    }

    #[test]
    fn ignore_covers_its_files_and_pattern() {
        let found = find(
            Path::new("dotfiles/a/x.json"),
            &format!("gh = {}\n", github()),
            &[],
        );
        let [suspect] = found.as_slice() else {
            panic!("one suspect: {found:?}");
        };
        let ignore = |path: &str, pattern: Option<&str>| Ignore {
            path: path.into(),
            pattern: pattern.map(Into::into),
        };
        assert!(ignore("dotfiles/a/*.json", None).covers(suspect));
        assert!(ignore("dotfiles/**", Some("github-token")).covers(suspect));
        assert!(!ignore("dotfiles/**", Some("aws-access-key")).covers(suspect));
        assert!(!ignore("dotfiles/b/*", None).covers(suspect));
    }

    #[test]
    fn scan_reports_suspects_but_those_ignored() {
        let dir = temp_dir();
        fs::write(dir.join("a.conf"), format!("gh = {}\n", github())).unwrap();
        fs::write(dir.join("b.conf"), format!("gh = {}\n", github())).unwrap();

        let ignore = [Ignore {
            path: "b.conf".into(),
            pattern: Some("github-token".into()),
        }];
        let scanned = scan(&dir, Source::Repository, &[], &ignore).unwrap();

        let places: Vec<_> = scanned
            .suspects
            .iter()
            .map(|s| (s.path.display().to_string(), s.line))
            .collect();
        assert_eq!(places, vec![("a.conf".to_string(), 1)]);
        assert!(scanned.findings.is_empty());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn scan_staged_reports_suspects_in_the_index() {
        let dir = temp_dir();
        git(&dir, &["init", "-q"]);
        fs::write(dir.join("a.conf"), format!("aws = {}\n", aws())).unwrap();
        git(&dir, &["add", "a.conf"]);

        let scanned = scan(&dir, Source::Staged, &[], &[]).unwrap();

        assert_eq!(scanned.suspects.len(), 1);
        assert_eq!(scanned.suspects[0].pattern.id, "aws-access-key");
        fs::remove_dir_all(&dir).ok();
    }

    fn answer(input: &str, taken: &[&str]) -> (Answer, String) {
        let found = find(Path::new("a.conf"), &format!("gh = {}\n", github()), &[]);
        let places = [
            PromptPlace::Package("d_app".into()),
            PromptPlace::Profile("default".into()),
            PromptPlace::Config,
        ];
        let mut out = vec![];
        let answer = ask(
            &found,
            &places,
            |n| taken.contains(&n),
            &mut input.as_bytes(),
            &mut out,
        )
        .unwrap();
        (answer, String::from_utf8(out).unwrap())
    }

    #[test]
    fn ask_takes_the_defaults() {
        let (answer, printed) = answer("m\n\n\n\n", &[]);
        assert_eq!(
            answer,
            Answer::Secret {
                name: "GITHUB_TOKEN".into(),
                place: PromptPlace::Package("d_app".into()),
                prompt: "Value of GITHUB_TOKEN".into(),
            }
        );
        assert!(printed.contains("a.conf:1: gh = ***"), "{printed}");
        assert!(!printed.contains(&github()), "{printed}");
    }

    #[test]
    fn ask_asks_again_for_a_bad_or_taken_name_and_a_place_out_of_range() {
        let (answer, printed) = answer("x\nm\n1BAD\nGH\nGH_TOKEN\n7\n3\nMy token\n", &["GH"]);
        assert_eq!(
            answer,
            Answer::Secret {
                name: "GH_TOKEN".into(),
                place: PromptPlace::Config,
                prompt: "My token".into(),
            }
        );
        assert!(printed.contains("letters, digits and _"), "{printed}");
        assert!(printed.contains("`GH` is in use already"), "{printed}");
    }

    #[test]
    fn ask_suggests_a_free_name() {
        let (answer, _) = answer("m\n\n\n\n", &["GITHUB_TOKEN"]);
        assert!(
            matches!(answer, Answer::Secret { ref name, .. } if name == "GITHUB_TOKEN_2"),
            "{answer:?}"
        );
    }

    #[test]
    fn ask_skips_at_the_end_of_input_and_ignores_on_i() {
        assert_eq!(answer("", &[]).0, Answer::Skip);
        assert_eq!(answer("m\nNAME\n", &[]).0, Answer::Skip);
        assert_eq!(answer("i\n", &[]).0, Answer::Ignore);
        assert_eq!(answer("s\n", &[]).0, Answer::Skip);
    }

    /// A repository with the package `d_app` (`dotfiles/d_app`), whose `a.conf` and `b.conf` hold the same GitHub
    /// token, and its config and context.
    fn repo() -> (std::path::PathBuf, Config, Context) {
        let dir = temp_dir().canonicalize().unwrap();
        fs::create_dir_all(dir.join("dotfiles/d_app")).unwrap();
        fs::write(
            dir.join("dotfiles/d_app/a.conf"),
            format!("color = {{{{ COLOR }}}}\ngh = {}\n", github()),
        )
        .unwrap();
        fs::write(dir.join("dotfiles/d_app/b.conf"), format!("{}\n", github())).unwrap();
        let table: toml::Table = r#"
[variables]
COLOR = "red"

[packages.d_app]
src = "dotfiles/d_app"
dest = "~/.app"

[profiles.default]
dependencies = ["d_app"]
"#
        .parse()
        .unwrap();
        let conf = Config::from_table(&table).unwrap();
        conf.save(&dir).unwrap();
        let (ctx, _) = Context::new(&dir, &conf, None, false).unwrap();
        (dir, conf, ctx)
    }

    fn run_adopt(dir: &Path, conf: &mut Config, ctx: &mut Context, input: &str) -> String {
        let suspects = scan(dir, Source::Repository, &[], &conf.scan.ignore)
            .unwrap()
            .suspects;
        assert_eq!(suspects.len(), 2, "{suspects:?}");
        let mut out = vec![];
        let adopted = adopt(
            dir,
            Source::Repository,
            conf,
            ctx,
            suspects,
            &mut input.as_bytes(),
            &mut out,
        )
        .unwrap();
        assert!(
            adopted.left.is_empty() && adopted.unfixed.is_empty(),
            "{adopted:?}"
        );
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn adopt_makes_a_value_a_secret_everywhere_it_is() {
        let (dir, mut conf, mut ctx) = repo();

        let printed = run_adopt(&dir, &mut conf, &mut ctx, "m\nGH_TOKEN\n1\nGitHub token\n");

        assert_eq!(
            fs::read_to_string(dir.join("dotfiles/d_app/a.conf")).unwrap(),
            "color = {{ COLOR }}\ngh = {{ GH_TOKEN }}\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("dotfiles/d_app/b.conf")).unwrap(),
            "{{ GH_TOKEN }}\n"
        );
        let stored: toml::Table = fs::read_to_string(dir.join(".uservariables.toml"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(stored["GH_TOKEN"].as_str(), Some(github().as_str()));
        let saved = Config::from_path(&dir).unwrap();
        assert_eq!(
            saved.packages["d_app"]
                .prompts
                .get("GH_TOKEN")
                .map(String::as_str),
            Some("GitHub token")
        );
        assert!(
            fs::read_to_string(dir.join(".gitignore"))
                .unwrap()
                .contains(".uservariables.toml")
        );
        assert!(
            printed.contains("dotfiles/d_app/a.conf:2: put {{ GH_TOKEN }} in place"),
            "{printed}"
        );
        assert!(!printed.contains(&github()), "never the value: {printed}");
        assert!(
            scan(&dir, Source::Repository, &ctx.secrets(), &[])
                .unwrap()
                .suspects
                .is_empty(),
            "nothing left"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn adopt_ignores_a_value_from_then_on() {
        let (dir, mut conf, mut ctx) = repo();

        let printed = run_adopt(&dir, &mut conf, &mut ctx, "i\n");

        let saved = Config::from_path(&dir).unwrap();
        assert_eq!(saved.scan.ignore.len(), 2, "{:?}", saved.scan.ignore);
        assert!(
            scan(&dir, Source::Repository, &[], &saved.scan.ignore)
                .unwrap()
                .suspects
                .is_empty()
        );
        assert!(
            printed.contains("Ignoring github-token in 'dotfiles/d_app/a.conf'"),
            "{printed}"
        );
        assert!(!dir.join(".uservariables.toml").exists(), "nothing stored");
        fs::remove_dir_all(&dir).ok();
    }
}

#[test]
fn a_prompt_goes_where_it_is_asked_for_and_its_name_is_then_taken() {
    use crate::config::{Config, PromptPlace};
    let mut conf = Config::new();
    for (place, name) in [
        (PromptPlace::Profile("work".into()), "A"),
        (PromptPlace::Config, "B"),
    ] {
        assert!(!conf.declares(name));
        conf.add_prompt(&place, name, "?").unwrap();
        assert!(conf.declares(name));
    }
    assert_eq!(conf.profiles["work"].prompts["A"], "?");
    assert_eq!(conf.prompts["B"], "?");
    assert!(
        conf.add_prompt(&PromptPlace::Package("none".into()), "C", "?")
            .is_err()
    );
}
