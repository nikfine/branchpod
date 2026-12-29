//! Project configuration: `branchpod.toml` (committed) layered with `branchpod.local.toml`
//! (git-ignored, per user).
//!
//! The project file is read from the worktree, so every branch carries its own version. The local
//! file is read from the main checkout, because git-ignored files do not exist in a fresh worktree.
//!
//! Layering: tables are merged key by key, every other value (including arrays such as `[[file]]`)
//! is replaced as a whole by the local file.
//!
//! Without a project file the local file alone is the configuration (a project whose team does not
//! commit one), and it must then set `version` itself. With neither file there is no configuration.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) const PROJECT_FILE: &str = "branchpod.toml";
pub(crate) const LOCAL_FILE: &str = "branchpod.local.toml";
pub(crate) const SCHEMA_VERSION: u32 = 1;

/// Whose business is the user, not the project: only the local file may have them. They are no part of
/// the pod either, so changing them does not make the config another one.
const PERSONAL: [&str; 3] = ["max_pods", "min_free_memory", "plugin"];

message_error!(
    /// There is none at all: the project does not use `bp`.
    Missing
);
message_error!(
    /// It was read, and has to be corrected.
    Invalid
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    /// Config schema version. Required, so that a future format change is detected, not guessed.
    pub(crate) version: u32,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_pods: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) min_free_memory: Option<crate::memory::Threshold>,

    /// Named ports, referenced as `{{port.<name>}}`.
    #[serde(default)]
    pub(crate) port: std::collections::BTreeMap<String, PortSpec>,

    /// Git-ignored files carried over from the main checkout.
    #[serde(default)]
    pub(crate) file: Vec<FileSpec>,

    /// External resources managed by create/destroy commands (containers, volumes, sync sessions).
    #[serde(default)]
    pub(crate) command: Vec<CommandSpec>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) readiness: Option<ReadinessSpec>,

    /// Long-running processes under the supervisor.
    #[serde(default)]
    pub(crate) service: Vec<ServiceSpec>,

    /// Programs `bp-<name>` on `PATH` that are told what happens to the pod.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) plugin: BTreeMap<String, PluginSpec>,

    /// Of the TOML it was read from, both files together. Not of the fields above: one that a later
    /// version adds, with a default, must not make every config another one.
    #[serde(skip)]
    pub(crate) hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PortSpec {
    /// Inclusive range `[first, last]` to allocate from.
    pub(crate) range: [u16; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum FileMode {
    /// Plain copy.
    Copy,
    /// Copy-on-write clone where the filesystem supports it, plain copy otherwise.
    Reflink,
    /// Symlink (junction for directories on Windows) pointing into the main checkout.
    Link,
    /// Copy with `{{var}}` substitution and literal `replace` rules applied.
    Template,
    /// Known and intentionally not carried over; silences `bp doctor`.
    Ignore,
}

impl FileMode {
    /// The name used in the config.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            FileMode::Copy => "copy",
            FileMode::Reflink => "reflink",
            FileMode::Link => "link",
            FileMode::Template => "template",
            FileMode::Ignore => "ignore",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileSpec {
    /// Destination, relative to the worktree root.
    pub(crate) path: String,
    pub(crate) mode: FileMode,
    /// Source, relative to the main checkout. Defaults to `path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source: Option<String>,
    /// A missing source is skipped instead of failing `bp up`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) optional: bool,
    /// Template mode: substitute `{{var}}` in the source. `false` for sources that legitimately
    /// contain `{{ }}` (Blade, Vue); only `replace` rules are applied then. A few literal `{{`
    /// can instead be written `{{{{`.
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub(crate) vars: bool,
    /// Literal find/replace rules, applied after `{{var}}` substitution. Template mode only.
    /// A rule that matches nothing is an error, so drift in the source file is noticed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) replace: Vec<Replace>,
}

fn yes() -> bool {
    true
}

fn is_yes(value: &bool) -> bool {
    *value
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

impl FileSpec {
    /// Source path relative to the main checkout.
    pub(crate) fn source(&self) -> &str {
        self.source.as_deref().unwrap_or(&self.path)
    }

    /// Identity of the resource in the ledger: the normalized destination path.
    pub(crate) fn name(&self) -> String {
        normalize(&self.path)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Replace {
    /// Text to find, taken literally (no `{{var}}`). It is matched against the rendered text, so
    /// a source `{{{{x}}` is found as `{{x}}`.
    pub(crate) find: String,
    /// Replacement; may contain `{{var}}` references, also with `vars = false`.
    pub(crate) with: String,
}

/// What becomes of the stdout of a command's `create`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum OutputMode {
    /// Text, recorded in the ledger: `{{command.<name>.stdout}}`.
    #[default]
    Stdout,
    /// Kept byte for byte in a file of the pod's state and recorded nowhere:
    /// `{{command.<name>.file}}` is its path.
    File,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommandSpec {
    /// Referenced as `{{command.<name>.stdout}}` or `{{command.<name>.file}}` by later resources.
    pub(crate) name: String,
    /// Argument array; executed without a shell.
    pub(crate) create: Vec<String>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub(crate) output: OutputMode,
    /// Argument array run when `bp up` finds the pod there already, to start again what `create`
    /// made (a container that was stopped); may reference this command's captured output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) start: Option<Vec<String>>,
    /// Argument array run on teardown; may reference this command's captured output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) destroy: Option<Vec<String>>,
    /// Argument array listing leftovers by label, pod, command, attempt and id as TSV; used by `bp gc`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) gc: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ServiceSpec {
    pub(crate) name: String,
    /// Argument array; executed without a shell.
    pub(crate) run: Vec<String>,
    /// Working directory relative to the worktree root. Defaults to the root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cwd: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(crate) env: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadinessSpec {
    pub(crate) run: Vec<String>,
    pub(crate) timeout_seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PluginSpec {
    #[serde(default = "plugin_timeout")]
    pub(crate) timeout_seconds: u64,
}

/// Enough for a request over the network, and short enough for a hook that waits for `bp`.
fn plugin_timeout() -> u64 {
    5
}

/// `bp` waits for plugins, so no config may make it wait for long.
const MAX_PLUGIN_TIMEOUT: u64 = 60;

impl Config {
    /// The names of the plugins with their time limits in seconds.
    pub(crate) fn plugins(&self) -> BTreeMap<String, u64> {
        let plugins = self.plugin.iter();
        plugins
            .map(|(name, spec)| (name.clone(), spec.timeout_seconds))
            .collect()
    }

    /// Loads the project file from `worktree` and layers the local file from `main_checkout` on top.
    /// Without a project file the local file alone is the configuration.
    pub(crate) fn load(worktree: &Path, main_checkout: Option<&Path>) -> Result<Config> {
        Self::load_with(worktree, main_checkout, Self::effective)
    }

    fn load_with(
        worktree: &Path,
        main_checkout: Option<&Path>,
        parse: fn(toml::Table) -> Result<Config>,
    ) -> Result<Config> {
        let project_path = worktree.join(PROJECT_FILE);
        let local_path = main_checkout.map(|main| main.join(LOCAL_FILE));
        let project = read_table(&project_path)?;
        for key in PERSONAL {
            if project
                .as_ref()
                .is_some_and(|table| table.contains_key(key))
            {
                return Err(Invalid(format!(
                    "{}: {key} belongs only in {LOCAL_FILE}",
                    project_path.display()
                ))
                .into());
            }
        }
        let local = match &local_path {
            Some(path) => read_table(path)?.map(|table| (path, table)),
            None => None,
        };

        let (value, source) = match (project, local) {
            (Some(mut value), Some((local_path, local))) => {
                merge(&mut value, local);
                let source = format!(
                    "{} with {} layered on top",
                    project_path.display(),
                    local_path.display()
                );
                (value, source)
            }
            (Some(value), None) => (value, project_path.display().to_string()),
            (None, Some((local_path, local))) => {
                // Without this check the error would be serde's bare "missing field `version`".
                if !local.contains_key("version") {
                    return Err(Invalid(format!(
                        "{} is the whole configuration here (there is no {PROJECT_FILE} in {}), \
                         so it must set `version = {SCHEMA_VERSION}`",
                        local_path.display(),
                        worktree.display()
                    ))
                    .into());
                }
                (local, local_path.display().to_string())
            }
            (None, None) => {
                let text = match &local_path {
                    Some(local_path) => format!(
                        "no configuration: neither {} nor {} exists",
                        project_path.display(),
                        local_path.display()
                    ),
                    None => format!(
                        "no {PROJECT_FILE} in {} (there is no main checkout to read {LOCAL_FILE} \
                         from: a bare repository or a separate git dir)",
                        worktree.display()
                    ),
                };
                return Err(Missing(text).into());
            }
        };

        // The config may come from another directory than the worktree, so every error names it.
        let invalid = || Invalid(format!("invalid configuration in {source}"));
        parse(value).with_context(invalid)
    }

    fn effective(mut table: toml::Table) -> Result<Config> {
        if let Some(value) = std::env::var_os("BP_MAX_PODS") {
            let n = value
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
                .context("BP_MAX_PODS must be a non-negative integer")?;
            table.insert("max_pods".into(), toml::Value::Integer(n.into()));
        }
        if let Some(value) = std::env::var_os("BP_MIN_FREE_MEMORY") {
            let value = value
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid BP_MIN_FREE_MEMORY"))?;
            crate::memory::Threshold::try_from(value.clone())
                .map_err(|why| anyhow::anyhow!("invalid BP_MIN_FREE_MEMORY: {why}"))?;
            table.insert("min_free_memory".into(), toml::Value::String(value));
        }
        Config::from_table(table)
    }

    fn from_table(mut table: toml::Table) -> Result<Config> {
        // Not part of the pod that resume must recognize.
        let personal = PERSONAL.map(|key| (key, table.remove(key)));
        // Comments, spelling and the order of keys are gone by now.
        let digest = Sha256::digest(serde_json::to_vec(&table)?);
        for (key, value) in personal {
            if let Some(value) = value {
                table.insert(key.into(), value);
            }
        }
        let mut config: Config = table.try_into()?;
        config.validate()?;
        config.hash = digest.iter().map(|b| format!("{b:02x}")).collect();
        Ok(config)
    }

    #[cfg(test)]
    pub(crate) fn parse(text: &str) -> Result<Config> {
        Config::from_table(toml::from_str(text)?)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.version != SCHEMA_VERSION {
            bail!(
                "unsupported config version {} (this build supports {SCHEMA_VERSION})",
                self.version
            );
        }

        for (name, port) in &self.port {
            check_name("port", name)?;
            let [first, last] = port.range;
            if first == 0 || first > last {
                bail!("port.{name}: range must be [first, last] with 0 < first <= last");
            }
        }

        for (name, plugin) in &self.plugin {
            check_name("plugin", name)?;
            if !(1..=MAX_PLUGIN_TIMEOUT).contains(&plugin.timeout_seconds) {
                bail!("plugin.{name}: timeout_seconds must be from 1 to {MAX_PLUGIN_TIMEOUT}");
            }
        }

        let mut paths = BTreeSet::new();
        for file in &self.file {
            check_relative(&file.path).with_context(|| format!("file {:?}", file.path))?;
            if let Some(source) = &file.source {
                check_relative(source).with_context(|| format!("file {:?}: source", file.path))?;
                if normalize(source).is_empty() {
                    bail!(
                        "file {:?}: source must name something inside the main checkout",
                        file.path
                    );
                }
            }
            if !file.replace.is_empty() && file.mode != FileMode::Template {
                bail!(
                    "file {:?}: `replace` is only allowed with mode = \"template\"",
                    file.path
                );
            }
            if file.replace.iter().any(|r| r.find.is_empty()) {
                bail!("file {:?}: `replace.find` must not be empty", file.path);
            }
            if !file.vars && file.mode != FileMode::Template {
                bail!(
                    "file {:?}: `vars` is only allowed with mode = \"template\"",
                    file.path
                );
            }
            if !file.vars && file.replace.is_empty() {
                bail!(
                    "file {:?}: a template with `vars = false` and no `replace` rules is a \
                     plain copy; use mode = \"copy\"",
                    file.path
                );
            }
            if file.mode == FileMode::Ignore && (file.optional || file.source.is_some()) {
                bail!(
                    "file {:?}: `optional` and `source` have no effect with mode = \"ignore\"",
                    file.path
                );
            }
            if normalize(&file.path).is_empty() {
                bail!(
                    "file {:?}: path must name something inside the worktree",
                    file.path
                );
            }
            // Case-insensitive: on Windows and macOS `.env` and `.ENV` are the same file, and the
            // same config must mean the same thing on every platform.
            if !paths.insert(normalize(&file.path).to_lowercase()) {
                bail!("file {:?} is listed twice", file.path);
            }
        }

        let mut names = BTreeSet::new();
        for command in &self.command {
            check_name("command", &command.name)?;
            if !names.insert(command.name.as_str()) {
                bail!("command {:?} is defined twice", command.name);
            }
            // The name becomes a file name, and the same config must mean the same thing on every
            // platform.
            if command.output == OutputMode::File && is_device_name(&command.name) {
                bail!(
                    "command {:?}: a command with output = \"file\" must not have the name of a \
                     Windows device",
                    command.name
                );
            }
            check_argv(&command.create)
                .with_context(|| format!("command.{}.create", command.name))?;
            for (field, argv) in [
                ("start", &command.start),
                ("destroy", &command.destroy),
                ("gc", &command.gc),
            ] {
                if let Some(argv) = argv {
                    check_argv(argv)
                        .with_context(|| format!("command.{}.{field}", command.name))?;
                }
            }
        }

        if let Some(hook) = &self.readiness {
            check_argv(&hook.run).context("readiness.run")?;
            if hook.timeout_seconds == 0
                || std::time::Instant::now()
                    .checked_add(std::time::Duration::from_secs(hook.timeout_seconds))
                    .is_none()
            {
                bail!("readiness.timeout_seconds must be positive and fit a deadline");
            }
        }

        let mut names = BTreeSet::new();
        for service in &self.service {
            check_name("service", &service.name)?;
            if !names.insert(service.name.as_str()) {
                bail!("service {:?} is defined twice", service.name);
            }
            check_argv(&service.run).with_context(|| format!("service.{}.run", service.name))?;
            if let Some(cwd) = &service.cwd {
                check_relative(cwd).with_context(|| format!("service.{}.cwd", service.name))?;
            }
        }

        Ok(())
    }
}

fn read_table(path: &Path) -> Result<Option<toml::Table>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        // Not UTF-8, as Windows PowerShell writes it.
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            return Err(e).with_context(|| Invalid(format!("cannot read {}", path.display())));
        }
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let table = text
        .parse::<toml::Table>()
        .with_context(|| Invalid(format!("cannot parse {}", path.display())))?;
    Ok(Some(table))
}

/// Merges `overlay` into `base`: tables recursively, everything else replaced.
fn merge(base: &mut toml::Table, overlay: toml::Table) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) => merge(b, o),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// Names become variable segments (`port.web`) and labels, so keep them boring.
pub(crate) fn check_name(kind: &str, name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if !ok {
        bail!("{kind} name {name:?} must match [a-z][a-z0-9_-]* (at most 64 characters)");
    }
    Ok(())
}

/// Names that Windows reserves for devices, in every directory. Windows 11 still opens the null
/// device for `nul`: output written there would be lost without an error.
fn is_device_name(name: &str) -> bool {
    matches!(name, "con" | "prn" | "aux" | "nul")
        || ["com", "lpt"].iter().any(|device| {
            name.strip_prefix(device)
                .is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
        })
}

fn check_argv(argv: &[String]) -> Result<()> {
    match argv.first() {
        None => bail!("argument array must not be empty"),
        Some(program) if program.trim().is_empty() => bail!("program name must not be empty"),
        Some(_) => Ok(()),
    }
}

/// Paths in config are relative to the worktree or the main checkout and must stay inside it.
fn check_relative(path: &str) -> Result<()> {
    if path.is_empty() {
        bail!("path must not be empty");
    }
    // Checked textually as well: on Unix `C:\x` is a valid relative file name, but the same
    // config must mean the same thing on every platform.
    let looks_absolute =
        path.starts_with('/') || path.starts_with('\\') || path.as_bytes().get(1) == Some(&b':');
    if looks_absolute {
        bail!("path must be relative");
    }
    for component in Path::new(path).components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir => bail!("path must not contain `..`"),
            Component::RootDir | Component::Prefix(_) => bail!("path must be relative"),
        }
    }
    if path.split(['/', '\\']).any(|segment| segment == "..") {
        bail!("path must not contain `..`");
    }
    // A drive letter in the middle (`a/C:/b`) makes Windows discard everything before it, and
    // `name:stream` writes an NTFS alternate data stream. `:` is not valid in Windows names.
    if path.contains(':') {
        bail!("path must not contain `:`");
    }
    Ok(())
}

pub(crate) fn normalize(path: &str) -> String {
    path.split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    // File layering tests must not inherit the invoking user's admission limits.
    fn load(worktree: &Path, main_checkout: Option<&Path>) -> Result<Config> {
        Config::load_with(worktree, main_checkout, Config::from_table)
    }

    const EXAMPLE: &str = r#"
        version = 1

        [port.web]
        range = [8001, 8020]

        [[file]]
        path = ".env"
        mode = "template"
        replace = [{ find = "localhost:8000", with = "localhost:{{port.web}}" }]

        [[file]]
        path = "node_modules"
        mode = "link"

        [[command]]
        name = "app"
        create = ["docker", "run", "-d", "--label", "bp.pod={{pod.id}}", "example/app"]
        destroy = ["docker", "rm", "-f", "-v", "{{command.app.stdout}}"]

        [[service]]
        name = "vite"
        run = ["npx", "vite", "--port", "{{port.web}}"]
        env = { NODE_ENV = "development" }
    "#;

    #[test]
    fn parses_example() {
        let config = Config::parse(EXAMPLE).unwrap();
        assert_eq!(config.port["web"].range, [8001, 8020]);
        assert_eq!(config.file[0].mode, FileMode::Template);
        assert_eq!(config.command[0].name, "app");
        assert_eq!(config.service[0].env["NODE_ENV"], "development");
    }

    #[test]
    fn mode_names_match_the_config() {
        use FileMode::*;
        for mode in [Copy, Reflink, Link, Template, Ignore] {
            assert_eq!(serde_json::to_value(mode).unwrap(), mode.as_str());
        }
    }

    #[test]
    fn rejects_unknown_fields() {
        let err = Config::parse("version = 1\n[[file]]\npath = 'a'\nmode = 'copy'\nsorce = 'b'\n");
        assert!(err.is_err());
    }

    #[test]
    fn requires_version() {
        assert!(Config::parse("").is_err());
        assert!(Config::parse("version = 2").is_err());
    }

    #[test]
    fn rejects_paths_escaping_the_tree() {
        for path in [
            "../x",
            "a/../../x",
            "/etc/x",
            "C:\\x",
            "\\\\server\\share",
            "a\\..\\..\\x",
            "x/C:/y",
            "x\\C:y",
            ".env:stream",
        ] {
            let text = format!("version = 1\n[[file]]\npath = '{path}'\nmode = 'copy'\n");
            assert!(Config::parse(&text).is_err(), "{path} should be rejected");
            let text =
                format!("version = 1\n[[file]]\npath = 'a'\nsource = '{path}'\nmode = 'copy'\n");
            assert!(
                Config::parse(&text).is_err(),
                "source {path} should be rejected"
            );
        }
    }

    #[test]
    fn rejects_replace_outside_template_mode() {
        let text = "version = 1\n[[file]]\npath = 'a'\nmode = 'copy'\nreplace = [{ find = 'x', with = 'y' }]\n";
        assert!(Config::parse(text).is_err());
    }

    #[test]
    fn template_options() {
        let base = "version = 1\n[[file]]\npath = 'a.blade.php'\n";
        let ok = format!(
            "{base}mode = 'template'\nvars = false\nreplace = [{{ find = 'x', with = 'y' }}]\noptional = true\n"
        );
        let config = Config::parse(&ok).unwrap();
        assert!(!config.file[0].vars);
        assert!(config.file[0].optional);
        // Defaults are left out when printed back.
        let printed = toml::to_string(&Config::parse(EXAMPLE).unwrap()).unwrap();
        assert!(
            !printed.contains("vars") && !printed.contains("optional"),
            "{printed}"
        );

        for bad in [
            format!("{base}mode = 'copy'\nvars = false\n"),
            format!("{base}mode = 'template'\nvars = false\n"),
            format!("{base}mode = 'ignore'\noptional = true\n"),
            "version = 1\n[[file]]\npath = './'\nmode = 'copy'\n".to_owned(),
            "version = 1\n[[file]]\npath = 'all'\nsource = '.'\nmode = 'copy'\n".to_owned(),
        ] {
            assert!(Config::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn command_output_modes() {
        let base = "version = 1\n[[command]]\ncreate = ['x']\nname = ";
        let mode = |text: &str| Config::parse(text).unwrap().command[0].output;
        assert_eq!(mode(&format!("{base}'env'\n")), OutputMode::Stdout);
        let stdout = format!("{base}'env'\noutput = 'stdout'\n");
        assert_eq!(mode(&stdout), OutputMode::Stdout);
        let file = format!("{base}'env'\noutput = 'file'\n");
        assert_eq!(mode(&file), OutputMode::File);
        assert!(Config::parse(&format!("{base}'env'\noutput = 'pipe'\n")).is_err());

        // The default is left out when printed back.
        let printed = |text: &str| toml::to_string(&Config::parse(text).unwrap()).unwrap();
        assert!(!printed(&stdout).contains("output"));
        assert!(printed(&file).contains("output = \"file\""));

        for name in ["nul", "con", "aux", "prn", "com1", "lpt9"] {
            let text = format!("{base}'{name}'\n");
            assert!(Config::parse(&text).is_ok(), "{name}");
            let err = Config::parse(&format!("{text}output = 'file'\n")).unwrap_err();
            assert!(format!("{err:#}").contains("Windows device"), "{err:#}");
        }
        for name in ["com", "com10", "console", "nul-1"] {
            let text = format!("{base}'{name}'\noutput = 'file'\n");
            assert!(Config::parse(&text).is_ok(), "{name}");
        }
    }

    #[test]
    fn rejects_duplicates_and_bad_names() {
        let dup = "version = 1\n[[service]]\nname = 'a'\nrun = ['x']\n[[service]]\nname = 'a'\nrun = ['y']\n";
        assert!(Config::parse(dup).is_err());
        let dup_file = "version = 1\n[[file]]\npath = 'a/b'\nmode = 'copy'\n[[file]]\npath = './a\\\\b'\nmode = 'link'\n";
        assert!(Config::parse(dup_file).is_err());
        let dup_case = "version = 1\n[[file]]\npath = '.env'\nmode = 'copy'\n[[file]]\npath = '.ENV'\nmode = 'copy'\n";
        assert!(Config::parse(dup_case).is_err());
        assert!(Config::parse("version = 1\n[port.Web]\nrange = [1, 2]\n").is_err());
        assert!(Config::parse("version = 1\n[port.web]\nrange = [9, 2]\n").is_err());
        assert!(Config::parse("version = 1\n[[service]]\nname = 's'\nrun = []\n").is_err());
    }

    #[test]
    fn local_file_overrides_tables_and_replaces_arrays() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("wt");
        let main = dir.path().join("main");
        fs::create_dir_all(&worktree).unwrap();
        fs::create_dir_all(&main).unwrap();
        fs::write(worktree.join(PROJECT_FILE), EXAMPLE).unwrap();
        fs::write(
            main.join(LOCAL_FILE),
            "[port.web]\nrange = [9001, 9005]\n[[file]]\npath = '.env'\nmode = 'copy'\n",
        )
        .unwrap();

        let config = load(&worktree, Some(&main)).unwrap();
        assert_eq!(config.port["web"].range, [9001, 9005]);
        assert_eq!(config.file.len(), 1);
        assert_eq!(config.file[0].mode, FileMode::Copy);
        assert_eq!(config.service.len(), 1);
    }

    #[test]
    fn only_the_user_enables_plugins_and_they_are_no_part_of_the_pod() {
        let (_dir, worktree, main) = checkouts();
        fs::write(worktree.join(PROJECT_FILE), EXAMPLE).unwrap();
        let without = load(&worktree, Some(&main)).unwrap();
        assert!(!toml::to_string(&without).unwrap().contains("plugin"));

        let local = "[plugin.notify]\n[plugin.chat]\ntimeout_seconds = 60\n";
        fs::write(main.join(LOCAL_FILE), local).unwrap();
        let config = load(&worktree, Some(&main)).unwrap();
        let plugins = [("chat".to_owned(), 60), ("notify".to_owned(), 5)];
        assert_eq!(config.plugins(), BTreeMap::from(plugins));
        assert_eq!(config.hash, without.hash);

        fs::write(worktree.join(PROJECT_FILE), format!("{EXAMPLE}{local}")).unwrap();
        let err = format!("{:#}", load(&worktree, Some(&main)).unwrap_err());
        assert!(err.contains("plugin belongs only in"), "{err}");

        for bad in [
            "[plugin.Notify]",
            "[plugin.'a/b']",
            "[plugin.a]\ntimeout_seconds = 0",
            "[plugin.a]\ntimeout_seconds = 61",
            "[plugin.a]\nrun = ['x']",
        ] {
            assert!(
                Config::parse(&format!("version = 1\n{bad}\n")).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn missing_project_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = format!("{:#}", load(dir.path(), None).unwrap_err());
        assert!(
            err.contains(PROJECT_FILE) && err.contains("no main checkout"),
            "{err}"
        );
    }

    /// A worktree and a main checkout side by side, with non-ASCII names.
    fn checkouts() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("wt-\u{e9}t\u{e9}");
        let main = dir.path().join("main-\u{43e}");
        fs::create_dir_all(&worktree).unwrap();
        fs::create_dir_all(&main).unwrap();
        (dir, worktree, main)
    }

    #[test]
    fn local_file_alone_is_the_whole_config() {
        let (_dir, worktree, main) = checkouts();
        fs::write(main.join(LOCAL_FILE), EXAMPLE).unwrap();
        let config = load(&worktree, Some(&main)).unwrap();
        assert_eq!(config, Config::parse(EXAMPLE).unwrap());

        // Run in the main checkout itself: both files are read from the same directory.
        assert_eq!(load(&main, Some(&main)).unwrap(), config);
        fs::write(
            main.join(PROJECT_FILE),
            "version = 1\n[port.api]\nrange = [7000, 7001]\n",
        )
        .unwrap();
        let layered = load(&main, Some(&main)).unwrap();
        assert_eq!(layered.port.len(), 2);
        assert_eq!(layered.command, config.command);
    }

    #[test]
    fn local_file_alone_must_set_version() {
        let (_dir, worktree, main) = checkouts();
        fs::write(main.join(LOCAL_FILE), "[port.web]\nrange = [8001, 8020]\n").unwrap();
        let err = format!("{:#}", load(&worktree, Some(&main)).unwrap_err());
        assert!(
            err.contains("must set `version = 1`") && err.contains(LOCAL_FILE),
            "{err}"
        );
        // Layered on a project file, the local file needs no version of its own.
        fs::write(worktree.join(PROJECT_FILE), "version = 1\n").unwrap();
        assert_eq!(
            load(&worktree, Some(&main)).unwrap().port["web"].range,
            [8001, 8020]
        );
    }

    #[test]
    fn no_config_names_both_places() {
        let (_dir, worktree, main) = checkouts();
        let err = format!("{:#}", load(&worktree, Some(&main)).unwrap_err());
        let project = worktree.join(PROJECT_FILE).display().to_string();
        let local = main.join(LOCAL_FILE).display().to_string();
        assert!(err.contains(&project) && err.contains(&local), "{err}");
    }

    #[test]
    fn errors_name_the_files_they_come_from() {
        let (_dir, worktree, main) = checkouts();
        fs::write(main.join(LOCAL_FILE), "version = 1\nport = 3\n").unwrap();
        let err = format!("{:#}", load(&worktree, Some(&main)).unwrap_err());
        assert!(
            err.contains(&main.join(LOCAL_FILE).display().to_string()),
            "{err}"
        );

        fs::write(worktree.join(PROJECT_FILE), "version = 1\n").unwrap();
        let err = format!("{:#}", load(&worktree, Some(&main)).unwrap_err());
        assert!(err.contains("layered on top"), "{err}");

        // Validation errors too, not only parse errors.
        fs::remove_file(worktree.join(PROJECT_FILE)).unwrap();
        let local = main.join(LOCAL_FILE).display().to_string();
        for (text, problem) in [
            ("version = 2\n", "unsupported config version 2"),
            (
                "version = 1\n[port.web]\nrange = [9, 3]\n",
                "port.web: range",
            ),
        ] {
            fs::write(main.join(LOCAL_FILE), text).unwrap();
            let err = format!("{:#}", load(&worktree, Some(&main)).unwrap_err());
            assert!(err.contains(&local) && err.contains(problem), "{err}");
        }
    }
}
