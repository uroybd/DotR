use std::{
    collections::HashMap,
    env, fs,
    io::{self},
    path::{Path, PathBuf},
};

use serde::Serialize;
use toml::Table;

use crate::{
    config::Config,
    outln,
    profile::Profile,
    prompt_store,
    utils::{LogLevel, cprintln},
};

#[cfg(test)]
mod tests;

/// Machine-local override for the Bitwarden note name, checked as an env
/// var first, then as a key in `.uservariables.toml` - same name either
/// way, so it's one thing to remember.
const BITWARDEN_NOTE_OVERRIDE_KEY: &str = "DOTR_BITWARDEN_NOTE";

const DOTR_PROFILE_KEY: &str = "DOTR_PROFILE";

/// The machine-local answers file at the repository root: prompted answers (secrets among them) and other local
/// variables. It must stay out of version control (`Config::ensure_gitignore`).
pub const USERVARIABLES_FILE: &str = ".uservariables.toml";

#[derive(Debug, Clone, Serialize)]
pub struct Context {
    pub working_dir: PathBuf,
    variables: Table,
    user_variables: Table,
    pub profile: Profile,
    pub symlink: bool,
}

impl Context {
    pub fn get_variable(&self, key: &str) -> Option<&toml::Value> {
        self.variables.get(key)
    }

    pub fn get_user_variable(&self, key: &str) -> Option<&toml::Value> {
        self.user_variables.get(key)
    }

    pub fn get_profile_variable(&self, key: &str) -> Option<&toml::Value> {
        self.profile.variables.get(key)
    }

    pub fn get_platform_variable(&self, key: &str) -> Option<&toml::Value> {
        self.profile.platform_variables.get(key)
    }

    pub fn get_context_variable(&self, key: &str) -> Option<&toml::Value> {
        self.get_user_variable(key)
            .or_else(|| self.get_profile_variable(key))
            .or_else(|| self.get_platform_variable(key))
            .or_else(|| self.get_variable(key))
    }

    pub fn set_profile(&mut self, profile: Profile) {
        self.profile = profile;
    }

    pub fn get_prompted_variables(
        &mut self,
        conf: &Config,
        packages: Option<&[String]>,
    ) -> anyhow::Result<Table> {
        self.get_prompted_variables_with_io(
            conf,
            packages,
            &mut std::io::stdin().lock(),
            &mut std::io::stdout(),
        )
    }

    // `variables` here is `self.variables` - it already has
    // DOTR_BITWARDEN_NOTE fully resolved and folded in (see
    // `Context::new`), so there's no need to re-resolve it here.
    fn get_backend(
        profile: &Profile,
        conf: &Config,
        variables: &Table,
    ) -> Box<dyn prompt_store::PromptStoreBackend> {
        let backend_type = profile
            .prompt_backend
            .or(conf.prompt_backend)
            .unwrap_or_default();
        match backend_type {
            prompt_store::PromptBackendType::File => Box::new(prompt_store::FileStore::new()),
            prompt_store::PromptBackendType::Keychain => {
                Box::new(prompt_store::KeychainStore::new())
            }
            prompt_store::PromptBackendType::Bitwarden => {
                let note = variables
                    .get(BITWARDEN_NOTE_OVERRIDE_KEY)
                    .and_then(|v| v.as_str())
                    .unwrap_or(prompt_store::DEFAULT_BITWARDEN_NOTE)
                    .to_string();
                Box::new(prompt_store::BitwardenStore::new(note))
            }
        }
    }

    pub fn get_prompts(
        profile: &Profile,
        conf: &Config,
        packages: Option<&[String]>,
    ) -> anyhow::Result<HashMap<String, String>> {
        // config -> profile -> package, later wins.
        let mut prompts = conf.prompts.clone();
        for (key, prompt) in &profile.prompts {
            prompts.insert(key.clone(), prompt.clone());
        }
        for package in conf.filter_packages(profile, packages, false)?.values() {
            for (key, prompt) in &package.prompts {
                prompts.insert(key.clone(), prompt.clone());
            }
        }
        Ok(prompts)
    }

    /// Loads the answers the configured backend already holds for this profile's prompts, asking for none: what a
    /// command with nobody to answer (a pre-commit hook running `dotr scan`) can know.
    pub fn load_stored_answers(&mut self, conf: &Config) -> anyhow::Result<()> {
        let missing_keys: Vec<String> = Self::get_prompts(&self.profile, conf, None)?
            .into_keys()
            .filter(|key| !self.user_variables.contains_key(key))
            .collect();
        if missing_keys.is_empty() {
            return Ok(());
        }
        let mut backend = Self::get_backend(&self.profile, conf, &self.variables);
        let stored = backend.get(&self.working_dir, &missing_keys)?;
        self.user_variables.extend(stored);
        Ok(())
    }

    /// Saves `value` as the answer to the prompt `name` in the configured backend (file, keychain or Bitwarden) and
    /// makes it a secret of this run: what turning a value found in a file into a variable stores. The file backend
    /// keeps `.uservariables.toml` out of git first.
    pub fn store_secret(&mut self, conf: &Config, name: &str, value: &str) -> anyhow::Result<()> {
        let backend_type = self
            .profile
            .prompt_backend
            .or(conf.prompt_backend)
            .unwrap_or_default();
        if backend_type == prompt_store::PromptBackendType::File {
            Config::ensure_gitignore(&self.working_dir)?;
        }
        let mut backend = Self::get_backend(&self.profile, conf, &self.variables);
        let mut records = backend.get(&self.working_dir, &[name.to_string()])?;
        let value = toml::Value::String(value.to_string());
        records.insert(name.to_string(), value.clone());
        backend.save(&self.working_dir, &records)?;
        self.user_variables.insert(name.to_string(), value);
        Ok(())
    }

    fn get_prompted_variables_with_io<R: io::BufRead, W: io::Write>(
        &mut self,
        conf: &Config,
        packages: Option<&[String]>,
        reader: &mut R,
        writer: &mut W,
    ) -> Result<Table, anyhow::Error> {
        // config -> profile -> package, later wins.
        let prompts = Self::get_prompts(&self.profile, conf, packages)?;
        let missing_keys: Vec<String> = prompts
            .keys()
            .filter(|key| !self.user_variables.contains_key(*key))
            .cloned()
            .collect();

        let mut store = self.user_variables.clone();
        if missing_keys.is_empty() {
            return Ok(store);
        }

        // Only reach for the configured backend once we know something is
        // actually missing from what `Context::new` already loaded from
        // .uservariables.toml - so e.g. `dotr packages list` never touches
        // Keychain or triggers a Bitwarden unlock just because a Context
        // was constructed.
        let mut backend = Self::get_backend(&self.profile, conf, &self.variables);
        let existing = backend.get(&self.working_dir, &missing_keys)?;
        let mut dirty = false;

        for key in &missing_keys {
            if let Some(value) = existing.get(key) {
                store.insert(key.clone(), value.clone());
                continue;
            }
            let message = &prompts[key];
            match get_prompted_variables(message, &mut *reader, &mut *writer) {
                Ok(input) => {
                    store.insert(key.clone(), toml::Value::String(input));
                    dirty = true;
                }
                Err(e) => {
                    cprintln(
                        &format!("Error getting prompted variable '{key}': {e}"),
                        &LogLevel::Warning,
                    );
                }
            }
        }

        if dirty {
            backend.save(&self.working_dir, &store)?;
        }
        self.user_variables = store.clone();
        Ok(store)
    }

    pub fn save_to_uservariables(
        &mut self,
        key: &str,
        val: toml::Value,
    ) -> Result<(), anyhow::Error> {
        let mut on_disk = Self::parse_uservariables(&self.working_dir)?;
        on_disk.insert(key.to_string(), val.clone());
        let toml_string = toml::to_string(&on_disk)?;
        let path = self.working_dir.join(USERVARIABLES_FILE);
        fs::write(&path, toml_string)?;
        self.user_variables.insert(key.to_string(), val);
        Ok(())
    }

    pub fn parse_uservariables(cwd: &Path) -> Result<Table, anyhow::Error> {
        let path = cwd.join(USERVARIABLES_FILE);
        if path.exists() {
            let content = fs::read_to_string(&path)?;
            let table: Table = toml::de::from_str(&content).map_err(|e| {
                anyhow::anyhow!(
                    "Failed to parse .uservariables.toml at '{}': {}",
                    path.display(),
                    e
                )
            })?;
            Ok(table)
        } else {
            Ok(Table::new())
        }
    }

    pub fn new(
        working_dir: &Path,
        conf: &Config,
        profile_name: Option<&str>,
        create_profile_if_missing: bool,
    ) -> Result<(Self, bool), anyhow::Error> {
        let mut variables = conf.variables.clone();
        for (key, value) in std::env::vars() {
            variables.insert(key, toml::Value::String(value));
        }
        // .uservariables.toml is always plaintext on disk, regardless of
        // the configured backend - reading it is always cheap and never
        // touches Keychain or triggers a Bitwarden unlock, unlike actually
        // constructing those backends (which stays lazy, deferred to
        // `get_prompted_variables_with_io`). So the whole file becomes
        // `user_variables` unconditionally here: users can define any
        // variable in it directly (not just answers to declared prompts),
        // same as before - it's only *prompted* variables that route to
        // whichever backend is configured instead of landing here when
        // that backend isn't `file`. DOTR_PROFILE / DOTR_BITWARDEN_NOTE
        // bootstrap overrides are also read from here, since profile (and
        // therefore backend) selection needs them before it knows which
        // backend to ask.
        let user_variables = Self::parse_uservariables(working_dir)?;
        // DOTR_PROFILE: the file wins over the environment if both are set,
        // for *resolving* which profile is active below - `variables` gets
        // overwritten right after with whichever profile actually ends up
        // active (which also correctly reflects an explicit `--profile`,
        // overriding both env and file). That's what makes it always
        // available in templates, even when nothing overrides it anywhere
        // and `default` is used implicitly - it wouldn't otherwise exist.
        if let Some(value) = user_variables.get(DOTR_PROFILE_KEY) {
            variables.insert(DOTR_PROFILE_KEY.to_string(), value.clone());
        }
        let (profile, created) = Self::get_profile_from_config(
            conf,
            profile_name,
            create_profile_if_missing,
            &variables,
        )?;
        variables.insert(
            DOTR_PROFILE_KEY.to_string(),
            toml::Value::String(profile.name.clone()),
        );
        // DOTR_BITWARDEN_NOTE: resolved fully now, through the same chain
        // `get_backend` used to run lazily - and always stored, even when
        // Bitwarden isn't the active backend at all, for the same
        // always-available-in-templates reason as DOTR_PROFILE above.
        let bitwarden_note = resolve_bitwarden_note(
            env::var(BITWARDEN_NOTE_OVERRIDE_KEY).ok(),
            &user_variables,
            profile.bitwarden_note.as_deref(),
            conf.bitwarden_note.as_deref(),
        );
        variables.insert(
            BITWARDEN_NOTE_OVERRIDE_KEY.to_string(),
            toml::Value::String(bitwarden_note),
        );
        Ok((
            Self {
                working_dir: working_dir.to_path_buf(),
                variables,
                user_variables,
                profile,
                symlink: conf.symlink,
            },
            created,
        ))
    }

    pub fn get_profile_from_config(
        conf: &Config,
        pname: Option<&str>,
        create_if_missing: bool,
        variables: &Table,
    ) -> anyhow::Result<(Profile, bool)> {
        let profile_name = match pname {
            Some(name) => name.to_string(),
            None => crate::utils::get_opt_string_from_value(
                variables.get(DOTR_PROFILE_KEY),
                DOTR_PROFILE_KEY,
            )?
            .unwrap_or_else(|| "default".to_string()),
        };

        let profile = conf.profiles.get(&profile_name);
        if let Some(prof) = profile {
            return Ok((prof.clone(), false));
        } else if !create_if_missing && profile_name != "default" {
            anyhow::bail!("Profile {profile_name} not found");
        }
        Ok((Profile::new(&profile_name), true))
    }

    pub fn get_variables(&self) -> &Table {
        &self.variables
    }

    pub fn get_user_variables(&self) -> &Table {
        &self.user_variables
    }

    /// The variables whose values must never be written into a tracked file: everything answered at a prompt or
    /// kept in `.uservariables.toml` (which stays out of version control), except the two bootstrap settings.
    pub fn secret_names(&self) -> std::collections::BTreeSet<String> {
        self.user_variables
            .keys()
            .filter(|k| *k != DOTR_PROFILE_KEY && *k != BITWARDEN_NOTE_OVERRIDE_KEY)
            .cloned()
            .collect()
    }

    /// The secrets ([`Self::secret_names`]) that hold text, with their values, for finding them in files. A trailing line ending is
    /// left off: answers saved before prompts dropped the Enter still carry one, and the value is what to look for.
    pub fn secrets(&self) -> Vec<(String, String)> {
        self.secret_names()
            .into_iter()
            .filter_map(|name| {
                let value = self.user_variables.get(&name)?.as_str()?;
                let value = value.trim_end_matches(['\n', '\r']).to_string();
                Some((name, value))
            })
            .collect()
    }

    /// The variables a template outside any package sees. See [`Self::layered_variables`].
    pub fn get_context_variables(&self) -> Table {
        self.layered_variables(&Table::new())
    }

    /// The variables a template sees, each layer overriding the ones before: config and environment, the profile's
    /// platform, `package` (a package's own variables), the profile, then the user's (prompted) variables. The one
    /// place that order is written down.
    pub fn layered_variables(&self, package: &Table) -> Table {
        let mut vars = self.variables.clone();
        for layer in [
            &self.profile.platform_variables,
            package,
            &self.profile.variables,
            &self.user_variables,
        ] {
            vars.extend(layer.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        vars
    }

    pub fn extend_variables(&mut self, new_vars: Table) {
        self.variables.extend(new_vars);
    }

    pub fn print_variables(&self) {
        let variables = &self.get_context_variables();
        outln!("User Variables:");
        if variables.is_empty() {
            outln!("  (none)");
        } else {
            for (key, value) in variables {
                print_variable(key, value, 1);
            }
        }
    }
}

pub fn print_variable(key: &str, value: &toml::Value, level: usize) {
    let indent = "  ".repeat(level);
    match value {
        toml::Value::String(s) => {
            outln!("{indent}{key} = {s}");
        }
        toml::Value::Integer(i) => {
            outln!("{indent}{key} = {i}");
        }
        toml::Value::Float(f) => {
            outln!("{indent}{key} = {f}");
        }
        toml::Value::Boolean(b) => {
            outln!("{indent}{key} = {b}");
        }
        toml::Value::Table(t) => {
            outln!("{indent}{key} =");
            for (k, v) in t {
                print_variable(k, v, level + 1);
            }
        }
        toml::Value::Array(arr) => {
            outln!("{indent}{key} = [");
            for v in arr {
                let item_indent = "  ".repeat(level + 1);
                match v {
                    toml::Value::String(s) => {
                        outln!("{item_indent}- {s}");
                    }
                    toml::Value::Integer(i) => {
                        outln!("{item_indent}- {i}");
                    }
                    toml::Value::Float(f) => {
                        outln!("{item_indent}- {f}");
                    }
                    toml::Value::Boolean(b) => {
                        outln!("{item_indent}- {b}");
                    }
                    toml::Value::Table(_) | toml::Value::Array(_) => {
                        outln!("{item_indent}-");
                        print_variable("", v, level + 2);
                    }
                    toml::Value::Datetime(_) => {
                        outln!("{item_indent}- {v:?}");
                    }
                }
            }
            outln!("{indent}]");
        }
        toml::Value::Datetime(_) => {
            outln!("{indent}{key} = {value:?}");
        }
    }
}

/// env override -> .uservariables.toml override -> profile -> config ->
/// built-in default. Pure and env-free by design (the caller passes the
/// already-read env var in), so the precedence chain is directly testable
/// without mutating process env.
fn resolve_bitwarden_note(
    env_override: Option<String>,
    user_variables: &Table,
    profile_note: Option<&str>,
    config_note: Option<&str>,
) -> String {
    use crate::prompt_store::DEFAULT_BITWARDEN_NOTE;

    env_override
        .or_else(|| {
            user_variables
                .get(BITWARDEN_NOTE_OVERRIDE_KEY)
                .and_then(|v| v.as_str())
                .map(std::string::ToString::to_string)
        })
        .or_else(|| profile_note.map(std::string::ToString::to_string))
        .or_else(|| config_note.map(std::string::ToString::to_string))
        .unwrap_or_else(|| DEFAULT_BITWARDEN_NOTE.to_string())
}

fn get_prompted_variables<R: io::BufRead, W: io::Write>(
    prompt: &str,
    mut reader: R,
    mut writer: W,
) -> anyhow::Result<String> {
    // Prompt the user for input
    writer.write_all(format!("{prompt}\n>>> ").as_bytes())?;
    writer.flush()?;
    let mut input = String::new();
    reader.read_line(&mut input)?;
    // The answer, not the Enter that ended it: a newline kept here would land in every file using the variable.
    Ok(input.trim_end_matches(['\n', '\r']).to_string())
}
