//! `emx install-skill` and `emx print-skill` run as the built binary, in a
//! throwaway HOME, so the user's real skills store is never touched.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use emx::skill::{REFUSED_EXIT, SKILL_FILE, SKILL_NAME, STORE_ENV};

const SUCCESS: i32 = 0;
const FAILURE: i32 = 1;
const USAGE: i32 = 2;
const REFUSED: i32 = REFUSED_EXIT as i32;
const WORLD_WRITABLE: u32 = 0o002;

/// `emx ARGUMENTS` with HOME at `home` and no store variables but
/// `variables`.
fn emx(home: &Path, variables: &[(&str, &Path)], arguments: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_emx"));
    command
        .args(arguments)
        .current_dir(home)
        .env("HOME", home)
        .env_remove("XDG_DATA_HOME")
        .env_remove(STORE_ENV);
    for (name, value) in variables {
        command.env(name, value);
    }
    command.output().expect("running emx")
}

fn status(output: &Output) -> i32 {
    output.status.code().expect("exited, not signalled")
}

fn default_target(home: &Path) -> PathBuf {
    home.join("skills").join(SKILL_NAME)
}

fn print_skill(home: &Path) -> Vec<u8> {
    let output = emx(home, &[], &["print-skill"]);
    assert_eq!(status(&output), SUCCESS, "{output:?}");
    output.stdout
}

/// Every entry directly in `directory`, sorted.
fn entries(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .expect("read_dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

#[test]
fn print_skill_writes_only_the_skill() {
    let home = tempfile::tempdir().expect("tempdir");
    let markdown = print_skill(home.path());
    let text = String::from_utf8(markdown).expect("utf-8");
    assert!(text.starts_with("---\n"), "{text}");
    assert!(text.contains(&format!("\nname: {SKILL_NAME}\n")), "{text}");
    assert!(entries(home.path()).is_empty(), "print-skill wrote files");
}

#[test]
fn install_creates_the_default_store() {
    let home = tempfile::tempdir().expect("tempdir");
    let output = emx(home.path(), &[], &["install-skill"]);
    assert_eq!(status(&output), SUCCESS, "{output:?}");
    let target = default_target(home.path());
    assert_eq!(
        fs::read(target.join(SKILL_FILE)).expect("installed SKILL.md"),
        print_skill(home.path())
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(&target.display().to_string()), "{stdout}");
    let store = target.parent().expect("store");
    assert_eq!(entries(store), vec![SKILL_NAME.to_string()]);
    assert_eq!(
        entries(store.parent().expect("store parent")),
        vec!["skills".to_string()],
        "no staging left beside the store"
    );
    let mode = fs::metadata(target.join(SKILL_FILE))
        .expect("stat")
        .permissions()
        .mode();
    assert_eq!(mode & WORLD_WRITABLE, 0, "{mode:o}");
}

#[test]
fn identical_copy_is_left_alone() {
    let home = tempfile::tempdir().expect("tempdir");
    assert_eq!(status(&emx(home.path(), &[], &["install-skill"])), SUCCESS);
    let skill = default_target(home.path()).join(SKILL_FILE);
    let before = fs::metadata(&skill)
        .expect("stat")
        .modified()
        .expect("mtime");
    let output = emx(home.path(), &[], &["install-skill"]);
    assert_eq!(status(&output), SUCCESS, "{output:?}");
    let after = fs::metadata(&skill)
        .expect("stat")
        .modified()
        .expect("mtime");
    assert_eq!(before, after, "an identical copy was rewritten");
}

#[test]
fn modified_copy_is_refused_then_forced() {
    let home = tempfile::tempdir().expect("tempdir");
    assert_eq!(status(&emx(home.path(), &[], &["install-skill"])), SUCCESS);
    let target = default_target(home.path());
    let extra = target.join("notes.txt");
    fs::write(&extra, "the user's own file").expect("write");

    let refused = emx(home.path(), &[], &["install-skill"]);
    assert_eq!(status(&refused), REFUSED, "{refused:?}");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains(SKILL_NAME), "{stderr}");
    assert!(stderr.contains("--force"), "{stderr}");
    assert!(extra.exists(), "a refused install changed the copy");

    for flag in ["--force", "-f"] {
        fs::write(&extra, "the user's own file").expect("write");
        let forced = emx(home.path(), &[], &["install-skill", flag]);
        assert_eq!(status(&forced), SUCCESS, "{flag}: {forced:?}");
        assert_eq!(entries(&target), vec![SKILL_FILE.to_string()], "{flag}");
        assert_eq!(
            entries(target.parent().expect("store").parent().expect("parent")),
            vec!["skills".to_string()],
            "{flag}: no set-aside copy left"
        );
    }
}

#[test]
fn symlinked_copy_is_replaced_only_with_force() {
    let home = tempfile::tempdir().expect("tempdir");
    let elsewhere = home.path().join("elsewhere");
    fs::create_dir(&elsewhere).expect("mkdir");
    fs::write(elsewhere.join(SKILL_FILE), print_skill(home.path())).expect("write");
    let target = default_target(home.path());
    fs::create_dir_all(target.parent().expect("store")).expect("mkdir");
    std::os::unix::fs::symlink(&elsewhere, &target).expect("symlink");

    assert_eq!(
        status(&emx(home.path(), &[], &["install-skill"])),
        REFUSED,
        "a symlink is not an installed copy"
    );
    assert_eq!(
        status(&emx(home.path(), &[], &["install-skill", "--force"])),
        SUCCESS
    );
    assert!(
        fs::symlink_metadata(&target).expect("stat").is_dir(),
        "replaced by a real directory"
    );
    assert!(
        elsewhere.join(SKILL_FILE).exists(),
        "the link's target is not touched"
    );
}

#[test]
fn store_variable_wins_and_bad_values_fail() {
    let home = tempfile::tempdir().expect("tempdir");
    let data = home.path().join("data");
    let store = home.path().join("store");
    let output = emx(
        home.path(),
        &[("XDG_DATA_HOME", &data), (STORE_ENV, &store)],
        &["install-skill"],
    );
    assert_eq!(status(&output), SUCCESS, "{output:?}");
    assert!(store.join(SKILL_NAME).join(SKILL_FILE).exists());
    assert!(!data.exists(), "wrote under XDG_DATA_HOME");

    for bad in ["", "relative/store"] {
        let output = emx(
            home.path(),
            &[("XDG_DATA_HOME", &data), (STORE_ENV, Path::new(bad))],
            &["install-skill"],
        );
        assert_eq!(status(&output), FAILURE, "{bad:?}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(STORE_ENV), "{bad:?}: {stderr}");
        assert!(!data.exists(), "{bad:?}: fell back to XDG_DATA_HOME");
    }
}

#[test]
fn legacy_xdg_data_home_is_never_written() {
    let home = tempfile::tempdir().expect("tempdir");
    let data = home.path().join("data");
    let output = emx(home.path(), &[("XDG_DATA_HOME", &data)], &["install-skill"]);
    assert_eq!(status(&output), SUCCESS, "{output:?}");
    assert!(default_target(home.path()).join(SKILL_FILE).exists());
    assert!(!data.exists(), "wrote under the legacy XDG_DATA_HOME");
}

#[test]
fn dir_wins_expands_tilde_and_takes_relative_paths() {
    let home = tempfile::tempdir().expect("tempdir");
    let store = home.path().join("store");
    let absolute = home.path().join("absolute");
    let cases: [(&str, PathBuf); 3] = [
        (absolute.to_str().expect("utf-8"), absolute.clone()),
        ("~/tilde", home.path().join("tilde")),
        ("relative", home.path().join("relative")),
    ];
    for (dir, want) in cases {
        let output = emx(
            home.path(),
            &[(STORE_ENV, &store)],
            &["install-skill", "--dir", dir],
        );
        assert_eq!(status(&output), SUCCESS, "{dir}: {output:?}");
        assert_eq!(
            fs::read(want.join(SKILL_NAME).join(SKILL_FILE)).expect("installed SKILL.md"),
            print_skill(home.path()),
            "{dir}"
        );
    }
    assert!(!store.exists(), "--dir must win over {STORE_ENV}");
    assert!(
        !home.path().join("skills").exists(),
        "--dir must win over ~/skills"
    );
}

#[test]
fn empty_dir_is_a_usage_error() {
    let home = tempfile::tempdir().expect("tempdir");
    let output = emx(home.path(), &[], &["install-skill", "--dir", ""]);
    assert_eq!(status(&output), USAGE, "{output:?}");
    assert!(entries(home.path()).is_empty(), "empty --dir wrote files");
}

#[test]
fn symlinked_store_is_resolved() {
    let home = tempfile::tempdir().expect("tempdir");
    let real = home.path().join("real-store");
    fs::create_dir(&real).expect("mkdir");
    let link = home.path().join("store-link");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");
    let output = emx(home.path(), &[(STORE_ENV, &link)], &["install-skill"]);
    assert_eq!(status(&output), SUCCESS, "{output:?}");
    assert!(real.join(SKILL_NAME).join(SKILL_FILE).exists());
}
