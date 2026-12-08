//! The agent skill emx carries inside its binary, and the `install-skill`
//! and `print-skill` tools that hand it out, per the Skill
//! Self-Installation Specification v0.7 and the Skills Directory
//! Specification v0.4 (github.com/gherlein/skill-embedding-standard):
//! `install-skill` writes it
//! into the agent-neutral skills store, where skills-mapper (`sm sync`)
//! mirrors it into every agent's own skills folder.
//!
//! The store is resolved from `--dir` or the environment on every run and
//! nothing else is read: no config file, no network. The skill is written
//! crash-safely: staged beside the store and renamed into place, so the
//! store never holds a partial skill directory.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, DirBuilder, OpenOptions};
use std::hash::{BuildHasher, RandomState};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, bail};

/// The skill's name: its store directory and its `SKILL.md` frontmatter
/// `name`.
pub const SKILL_NAME: &str = "using-emx";
/// Overrides the default store; set but empty or relative is an error.
pub const STORE_ENV: &str = "SM_DEFAULT_STORE_DIR";
pub const SKILL_FILE: &str = "SKILL.md";
/// `install-skill` exits with this when a different copy is already
/// installed and `--force` was not given; failures exit 1.
pub const REFUSED_EXIT: u8 = 3;

/// Every file of the skill directory, by path relative to it. The
/// include path is the skill's source in the repository, so the binary
/// carries it and needs nothing beside it.
const SKILL_FILES: &[(&str, &[u8])] =
    &[(SKILL_FILE, include_bytes!("../skill/using-emx/SKILL.md"))];

const HOME: &str = "HOME";
const STORE_SUBDIRECTORY: &str = "skills";
const HOME_PREFIX: &str = "~/";
const HOME_ALONE: &str = "~";
/// Readable by everyone, writable only by the owner.
const DIRECTORY_MODE: u32 = 0o755;
const FILE_MODE: u32 = 0o644;
const STAGE_PREFIX: &str = ".install-skill-";
const ASIDE_PREFIX: &str = ".install-skill-old-";
/// How many staging names to try before giving up; a clash needs another
/// process to have picked the same random suffix.
const STAGE_ATTEMPTS: u32 = 16;

/// What `install-skill` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallOutcome {
    Installed,
    Replaced,
    /// An identical copy was already there; nothing changed.
    AlreadyInstalled,
    /// A different copy is there and `--force` was not given; nothing
    /// changed.
    Refused,
}

/// The carried `SKILL.md`, byte for byte.
pub fn skill_markdown() -> &'static [u8] {
    SKILL_FILES
        .iter()
        .find(|(path, _)| *path == SKILL_FILE)
        .map(|(_, contents)| *contents)
        .expect("the carried skill has a SKILL.md")
}

/// `emx print-skill`: the carried `SKILL.md` on stdout and nothing else.
pub fn print_skill() -> anyhow::Result<ExitCode> {
    let mut out = io::stdout().lock();
    out.write_all(skill_markdown())
        .and_then(|()| out.flush())
        .context("writing the skill to stdout")?;
    Ok(ExitCode::SUCCESS)
}

/// `emx install-skill [--dir DIR] [--force]`, in the process environment.
pub fn install_skill(force: bool, dir: Option<&Path>) -> anyhow::Result<ExitCode> {
    let env = |name: &str| std::env::var_os(name);
    let store = match dir {
        Some(dir) => {
            let cwd = std::env::current_dir().context("finding the current directory")?;
            dir_store_with(dir.as_os_str(), &env, &cwd)?
        }
        None => store_dir_with(&env)?,
    };
    let target = store.join(SKILL_NAME);
    match install_into(&store, force)? {
        InstallOutcome::Installed => println!("installed {SKILL_NAME} in {}", target.display()),
        InstallOutcome::Replaced => println!("replaced {SKILL_NAME} in {}", target.display()),
        InstallOutcome::AlreadyInstalled => {
            println!("{SKILL_NAME} is already installed in {}", target.display());
        }
        InstallOutcome::Refused => {
            eprintln!(
                "emx: refusing to replace {}: a different {SKILL_NAME} skill is installed there; \
                 pass --force to replace it",
                target.display()
            );
            return Ok(ExitCode::from(REFUSED_EXIT));
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The store `install-skill` writes to, before symlinks are resolved:
/// `SM_DEFAULT_STORE_DIR` if set (a leading `~/` is `HOME`), else
/// `$HOME/skills`. An empty or relative `SM_DEFAULT_STORE_DIR` is an error,
/// never a reason to fall back. The legacy `$XDG_DATA_HOME/skills` is never
/// chosen: only an explicit `--dir` or `SM_DEFAULT_STORE_DIR` can name it.
pub fn store_dir_with(env: &dyn Fn(&str) -> Option<OsString>) -> anyhow::Result<PathBuf> {
    if let Some(value) = env(STORE_ENV) {
        if value.is_empty() {
            bail!("{STORE_ENV} is set but empty");
        }
        let store = expand_home(&value, env)?;
        if !store.is_absolute() {
            bail!(
                "{STORE_ENV} is not an absolute path: {}",
                Path::new(&value).display()
            );
        }
        return Ok(store);
    }
    Ok(home(env)?.join(STORE_SUBDIRECTORY))
}

/// The folder `install-skill --dir DIR` writes to, instead of the store: a
/// leading `~/` (or exactly `~`) is `HOME` and a relative `DIR` is taken from
/// `cwd`. An empty `DIR` is an error; it never means "the default store".
pub fn dir_store_with(
    dir: &std::ffi::OsStr,
    env: &dyn Fn(&str) -> Option<OsString>,
    cwd: &Path,
) -> anyhow::Result<PathBuf> {
    if dir.is_empty() {
        bail!("--dir must not be empty");
    }
    let dir = expand_home(&dir.to_os_string(), env)?;
    Ok(if dir.is_absolute() {
        dir
    } else {
        cwd.join(dir)
    })
}

/// `~` or a leading `~/` becomes `HOME`; nothing else is expanded.
fn expand_home(
    value: &OsString,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> anyhow::Result<PathBuf> {
    let Some(text) = value.to_str() else {
        return Ok(PathBuf::from(value));
    };
    if text == HOME_ALONE {
        return home(env);
    }
    match text.strip_prefix(HOME_PREFIX) {
        Some(rest) => Ok(home(env)?.join(rest)),
        None => Ok(PathBuf::from(value)),
    }
}

fn home(env: &dyn Fn(&str) -> Option<OsString>) -> anyhow::Result<PathBuf> {
    match env(HOME).map(PathBuf::from) {
        Some(home) if home.is_absolute() => Ok(home),
        _ => bail!("cannot find the skills store: HOME is not set to an absolute path"),
    }
}

/// Installs the carried skill as `<store>/using-emx`, creating the store if
/// it is missing. The store's symlinks are resolved first, so the staging
/// directory lands beside the real store, on its filesystem.
pub fn install_into(store: &Path, force: bool) -> anyhow::Result<InstallOutcome> {
    DirBuilder::new()
        .recursive(true)
        .mode(DIRECTORY_MODE)
        .create(store)
        .with_context(|| format!("creating the skills store {}", store.display()))?;
    let store = fs::canonicalize(store)
        .with_context(|| format!("resolving the skills store {}", store.display()))?;
    let parent = store
        .parent()
        .with_context(|| format!("the skills store {} has no parent", store.display()))?;
    let target = store.join(SKILL_NAME);
    let existing = match fs::symlink_metadata(&target) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("inspecting {}", target.display()));
        }
    };
    if existing.is_some() {
        if matches_carried(&target)? {
            return Ok(InstallOutcome::AlreadyInstalled);
        }
        if !force {
            return Ok(InstallOutcome::Refused);
        }
    }
    let stage = stage_skill(parent)?;
    let placed = match existing {
        None => fs::rename(&stage, &target)
            .with_context(|| format!("moving the skill into {}", target.display())),
        Some(_) => replace(&stage, &target, parent),
    };
    if let Err(error) = placed {
        return Err(cleanup_after(error, &stage));
    }
    Ok(if existing.is_some() {
        InstallOutcome::Replaced
    } else {
        InstallOutcome::Installed
    })
}

/// Sets the old target aside, renames the staged skill into place, then
/// deletes the old one; if the staged skill cannot be placed, the old one
/// goes back.
fn replace(stage: &Path, target: &Path, parent: &Path) -> anyhow::Result<()> {
    let aside = unused_name(parent, ASIDE_PREFIX)?;
    fs::rename(target, &aside).with_context(|| format!("setting {} aside", target.display()))?;
    if let Err(error) = fs::rename(stage, target) {
        let restored = fs::rename(&aside, target);
        return Err(error).with_context(|| match restored {
            Ok(()) => format!("moving the skill into {}", target.display()),
            Err(restore) => format!(
                "moving the skill into {}; the old copy is left at {} ({restore})",
                target.display(),
                aside.display()
            ),
        });
    }
    fs::remove_dir_all(&aside).with_context(|| {
        format!(
            "{} is installed, but the old copy is left at {}",
            target.display(),
            aside.display()
        )
    })
}

/// Writes every carried file into a fresh staging directory in `parent`.
fn stage_skill(parent: &Path) -> anyhow::Result<PathBuf> {
    let stage = create_unique_dir(parent, STAGE_PREFIX)?;
    match write_files(&stage) {
        Ok(()) => Ok(stage),
        Err(error) => Err(cleanup_after(error, &stage)),
    }
}

fn write_files(stage: &Path) -> anyhow::Result<()> {
    for (relative, contents) in SKILL_FILES {
        let path = stage.join(relative);
        if let Some(directory) = path.parent() {
            DirBuilder::new()
                .recursive(true)
                .mode(DIRECTORY_MODE)
                .create(directory)
                .with_context(|| format!("creating {}", directory.display()))?;
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .open(&path)
            .with_context(|| format!("creating {}", path.display()))?;
        file.write_all(contents)
            .and_then(|()| file.sync_all())
            .with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(())
}

/// A new directory in `parent` named `prefix` + skill name + a random
/// suffix, created here so no other process can take the name.
fn create_unique_dir(parent: &Path, prefix: &str) -> anyhow::Result<PathBuf> {
    for _ in 0..STAGE_ATTEMPTS {
        let candidate = parent.join(random_name(prefix));
        match DirBuilder::new().mode(DIRECTORY_MODE).create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| format!("creating {}", candidate.display()));
            }
        }
    }
    bail!("cannot find an unused staging name in {}", parent.display())
}

/// A name in `parent` that nothing holds now, for a rename target.
fn unused_name(parent: &Path, prefix: &str) -> anyhow::Result<PathBuf> {
    for _ in 0..STAGE_ATTEMPTS {
        let candidate = parent.join(random_name(prefix));
        match fs::symlink_metadata(&candidate) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(candidate),
            Err(error) => {
                return Err(error).with_context(|| format!("inspecting {}", candidate.display()));
            }
            Ok(_) => {}
        }
    }
    bail!("cannot find an unused name in {}", parent.display())
}

/// `RandomState` is seeded randomly per instance, so any hash it gives is
/// an unpredictable suffix, without a random-number dependency.
fn random_name(prefix: &str) -> String {
    let suffix = RandomState::new().hash_one(std::process::id());
    format!("{prefix}{SKILL_NAME}.{suffix:016x}")
}

/// Removes the staging directory of a failed install; `error` stays the
/// reported cause, and a staging directory that cannot be removed is named
/// in it.
fn cleanup_after(error: anyhow::Error, stage: &Path) -> anyhow::Error {
    match fs::remove_dir_all(stage) {
        Ok(()) => error,
        Err(cleanup) => error.context(format!(
            "the staging directory {} is left behind ({cleanup})",
            stage.display()
        )),
    }
}

/// Whether `target` is a real directory (not a symlink) holding exactly
/// the carried files, byte for byte; modes and times do not count.
fn matches_carried(target: &Path) -> anyhow::Result<bool> {
    let metadata =
        fs::symlink_metadata(target).with_context(|| format!("inspecting {}", target.display()))?;
    if !metadata.is_dir() {
        return Ok(false);
    }
    let mut installed = BTreeMap::new();
    if !collect_files(target, target, &mut installed)? {
        return Ok(false);
    }
    let carried: BTreeMap<PathBuf, &[u8]> = SKILL_FILES
        .iter()
        .map(|(path, contents)| (PathBuf::from(path), *contents))
        .collect();
    Ok(installed.len() == carried.len()
        && installed
            .iter()
            .all(|(path, contents)| carried.get(path) == Some(&contents.as_slice())))
}

/// Reads every regular file under `directory` into `files`, by path
/// relative to `root`. Anything that is neither a file nor a directory (a
/// symlink, a socket) makes the copy differ: returns false.
fn collect_files(
    root: &Path,
    directory: &Path,
    files: &mut BTreeMap<PathBuf, Vec<u8>>,
) -> anyhow::Result<bool> {
    let entries =
        fs::read_dir(directory).with_context(|| format!("reading {}", directory.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("reading {}", directory.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("inspecting {}", path.display()))?;
        if file_type.is_dir() {
            if !collect_files(root, &path, files)? {
                return Ok(false);
            }
        } else if file_type.is_file() {
            let contents =
                fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            let relative = path
                .strip_prefix(root)
                .expect("a walked path is under its root")
                .components()
                .filter(|component| matches!(component, Component::Normal(_)))
                .collect();
            files.insert(relative, contents);
        } else {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(variables: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let variables: Vec<(String, OsString)> = variables
            .iter()
            .map(|(name, value)| (name.to_string(), OsString::from(value)))
            .collect();
        move |name| {
            variables
                .iter()
                .find(|(variable, _)| variable == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn carried_skill_declares_its_name() {
        let markdown = std::str::from_utf8(skill_markdown()).expect("utf-8");
        assert!(markdown.starts_with("---\n"), "frontmatter first");
        assert!(
            markdown.contains(&format!("\nname: {SKILL_NAME}\n")),
            "frontmatter name is {SKILL_NAME}"
        );
    }

    #[test]
    fn store_precedence() {
        let resolve = |variables: &[(&str, &str)]| store_dir_with(&environment(variables));
        assert_eq!(
            resolve(&[(HOME, "/h")]).expect("home"),
            PathBuf::from("/h/skills")
        );
        assert_eq!(
            resolve(&[(HOME, "/h"), ("XDG_DATA_HOME", "/d")]).expect("legacy xdg ignored"),
            PathBuf::from("/h/skills")
        );
        assert_eq!(
            resolve(&[(HOME, "/h"), ("XDG_DATA_HOME", "/d"), (STORE_ENV, "/s")]).expect("override"),
            PathBuf::from("/s")
        );
        assert_eq!(
            resolve(&[(HOME, "/h"), (STORE_ENV, "~/s")]).expect("tilde"),
            PathBuf::from("/h/s")
        );
        assert_eq!(
            resolve(&[(HOME, "/h"), (STORE_ENV, "~")]).expect("bare tilde"),
            PathBuf::from("/h")
        );
    }

    #[test]
    fn bad_override_does_not_fall_back() {
        let resolve = |variables: &[(&str, &str)]| store_dir_with(&environment(variables));
        let empty = resolve(&[(HOME, "/h"), (STORE_ENV, "")]).expect_err("empty");
        assert!(empty.to_string().contains(STORE_ENV), "{empty}");
        let relative = resolve(&[(HOME, "/h"), (STORE_ENV, "s")]).expect_err("relative");
        assert!(relative.to_string().contains(STORE_ENV), "{relative}");
        let other_user = resolve(&[(HOME, "/h"), (STORE_ENV, "~bob/s")]).expect_err("~user");
        assert!(other_user.to_string().contains(STORE_ENV), "{other_user}");
    }

    #[test]
    fn dir_expands_tilde_and_resolves_relative() {
        let env = environment(&[(HOME, "/h")]);
        let cwd = Path::new("/work");
        let resolve = |dir: &str| dir_store_with(std::ffi::OsStr::new(dir), &env, cwd);
        assert_eq!(resolve("/abs").expect("absolute"), PathBuf::from("/abs"));
        assert_eq!(resolve("~").expect("bare tilde"), PathBuf::from("/h"));
        assert_eq!(resolve("~/t").expect("tilde"), PathBuf::from("/h/t"));
        assert_eq!(
            resolve("rel").expect("relative"),
            PathBuf::from("/work/rel")
        );
        assert_eq!(
            resolve("~bob/x").expect("~user literal"),
            PathBuf::from("/work/~bob/x")
        );
        assert!(resolve("").is_err(), "empty --dir");
    }

    #[test]
    fn missing_home_is_an_error() {
        assert!(store_dir_with(&environment(&[])).is_err());
    }
}
