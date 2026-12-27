#![cfg(unix)]

use assert_cmd::Command as AssertCommand;
use fd_lock::RwLock;
use ghis::config::{Config, SshMode};
use predicates::prelude::*;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const GHIS_CONTROL_ENV: [&str; 14] = [
    "GHIS_CONFIG",
    "GHIS_PROFILE",
    "GHIS_BANNER_SHOWN",
    "GHIS_WRAPPER_ACTIVE",
    "GHIS_AGENT_WRAPPER_ACTIVE",
    "GHIS_AGENT_REAL_PATH",
    "GHIS_BYPASS",
    "GHIS_DISABLE_CHPWD",
    "GHIS_CHPWD_ENABLED",
    "GHIS_REPO_PROFILE",
    "GHIS_REPO_PROFILE_DISPLAY",
    "GHIS_REPO_ROOT",
    "GHIS_SHELL_INTEGRATION",
    "GHIS_SHELL_INTEGRATION_HEALTH",
];

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).expect("write executable");
    let mut permissions = fs::metadata(path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("permissions");
}

fn prepend_path(directory: &Path) -> String {
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(
        std::iter::once(directory.to_path_buf()).chain(std::env::split_paths(&inherited)),
    )
    .expect("PATH")
    .to_string_lossy()
    .into_owned()
}

/// Construct a ghis child with caller-side selection state removed.
///
/// Integration tests always provide their own HOME/XDG roots below.  Clearing
/// the ghis control variables as well prevents a developer's shell wrapper or
/// custom config from leaking into a child process and writing real user
/// state while the test suite is running.
fn isolated_ghis_command() -> AssertCommand {
    let mut command = AssertCommand::cargo_bin("ghis").expect("ghis binary");
    clear_ghis_assert_environment(&mut command);
    command
}

fn clear_ghis_assert_environment(command: &mut AssertCommand) {
    for key in GHIS_CONTROL_ENV {
        command.env_remove(key);
    }
}

fn clear_ghis_environment(command: &mut Command) {
    for key in GHIS_CONTROL_ENV {
        command.env_remove(key);
    }
}

fn isolated_git_command() -> AssertCommand {
    let mut command = AssertCommand::new("git");
    clear_ghis_assert_environment(&mut command);
    command
}

fn xdg_environment(temp: &TempDir) -> [(String, PathBuf); 4] {
    let root = fs::canonicalize(temp.path()).unwrap_or_else(|_| temp.path().to_owned());
    [
        ("HOME".into(), root.join("home")),
        ("XDG_CONFIG_HOME".into(), root.join("config")),
        ("XDG_CACHE_HOME".into(), root.join("cache")),
        ("XDG_STATE_HOME".into(), root.join("state")),
    ]
}

fn run_in_pseudo_terminal(command: &mut Command) -> io::Result<ExitStatus> {
    let mut master = -1;
    let mut slave = -1;
    if unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == -1
    {
        return Err(io::Error::last_os_error());
    }
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave) };
    for descriptor in [&master, &slave] {
        if unsafe { libc::fcntl(descriptor.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    let flags = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) };
    if flags == -1
        || unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
    {
        return Err(io::Error::last_os_error());
    }

    command
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave.try_clone()?));
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            #[cfg(target_os = "macos")]
            let tiocsctty = u64::from(libc::TIOCSCTTY);
            #[cfg(not(target_os = "macos"))]
            let tiocsctty = libc::TIOCSCTTY;
            if libc::ioctl(libc::STDIN_FILENO, tiocsctty, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    drop(slave);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut buffer = [0; 4096];
    loop {
        loop {
            match unsafe {
                libc::read(master.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len())
            } {
                count if count > 0 => {}
                0 => break,
                _ => {
                    let error = io::Error::last_os_error();
                    if matches!(error.raw_os_error(), Some(libc::EAGAIN) | Some(libc::EIO)) {
                        break;
                    }
                    return Err(error);
                }
            }
        }
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            child.kill()?;
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "pseudo-terminal command timed out",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn pseudo_terminal_shell(command: &str) -> Command {
    let mut pseudo_terminal = Command::new("script");
    #[cfg(target_os = "macos")]
    pseudo_terminal
        .args(["-q", "-e", "/dev/null", "/bin/sh", "-c"])
        .arg(command);
    #[cfg(not(target_os = "macos"))]
    pseudo_terminal
        .args(["-q", "-e", "-c"])
        .arg(command)
        .arg("/dev/null");
    pseudo_terminal
}

fn write_default_profile(temp: &TempDir) {
    let directory = temp.path().join("config/ghis");
    fs::create_dir_all(&directory).expect("config directory");
    fs::write(
        directory.join("config.toml"),
        r#"version = 1

[behavior]
default_profile = "personal"

[profiles.personal]
host = "github.com"
login = "alice"
git_name = "Alice"
git_email = "alice@example.test"
"#,
    )
    .expect("config");
}

fn assert_same_json_shape(default: &serde_json::Value, redacted: &serde_json::Value) {
    match (default, redacted) {
        (serde_json::Value::Object(left), serde_json::Value::Object(right)) => {
            assert_eq!(
                left.keys().collect::<Vec<_>>(),
                right.keys().collect::<Vec<_>>()
            );
            for (key, value) in left {
                assert_same_json_shape(value, &right[key]);
            }
        }
        (serde_json::Value::Array(left), serde_json::Value::Array(right)) => {
            assert_eq!(left.len(), right.len());
            for (left, right) in left.iter().zip(right) {
                assert_same_json_shape(left, right);
            }
        }
        (serde_json::Value::Null, serde_json::Value::Null)
        | (serde_json::Value::Bool(_), serde_json::Value::Bool(_))
        | (serde_json::Value::Number(_), serde_json::Value::Number(_))
        | (serde_json::Value::String(_), serde_json::Value::String(_)) => {}
        pair => panic!("JSON shape changed: {pair:?}"),
    }
}

fn assert_share_safe_json(output: &[u8], forbidden_path: &Path) -> serde_json::Value {
    let rendered = String::from_utf8_lossy(output);
    assert!(!rendered.contains(&forbidden_path.display().to_string()));
    assert!(!rendered.contains('\u{1b}'));
    assert!(!rendered.contains('\u{7}'));
    assert!(!rendered.contains("AAAA_SHARE_SAFE_KEY_MATERIAL"));
    serde_json::from_slice(output).expect("share-safe JSON")
}

#[test]
fn long_version_reports_build_provenance() {
    isolated_ghis_command()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::starts_with(format!(
            "ghis {}\n",
            env!("CARGO_PKG_VERSION")
        )))
        .stdout(predicate::str::contains("commit: "))
        .stdout(predicate::str::contains("tag: "))
        .stdout(predicate::str::contains("built: "))
        .stdout(predicate::str::contains("SOURCE_DATE_EPOCH: "))
        .stdout(predicate::str::contains("target: "))
        .stdout(predicate::str::contains("profile: "));
}

#[test]
fn profile_list_details_are_human_readable_and_match_show() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let directory = temp.path().join("config/ghis");
    fs::create_dir_all(&directory).expect("config directory");
    fs::write(
        directory.join("config.toml"),
        r#"version = 1

[profiles.personal]
host = "github.com"
login = "alice"
git_name = "Alice"
git_email = "alice@example.test"
description = "个人项目"

[profiles.work]
host = "github.example.test"
login = "alice-work"
git_name = "Alice Work"
git_email = "alice@work.example"
"#,
    )
    .expect("config");

    let configure = |command: &mut AssertCommand| {
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
    };
    let mut details = isolated_ghis_command();
    details.args(["profile", "list", "-d"]);
    configure(&mut details);
    let details = details.assert().success().get_output().stdout.clone();
    let details = String::from_utf8(details).expect("utf-8 details");
    assert_eq!(
        details,
        "Profile：personal\n描述：个人项目\n提交身份：Alice <alice@example.test>\nGitHub：alice@github.com\n签名：关闭\n\nProfile：work\n提交身份：Alice Work <alice@work.example>\nGitHub：alice-work@github.example.test\n签名：关闭\n"
    );

    let mut show = isolated_ghis_command();
    show.args(["profile", "show", "personal"]);
    configure(&mut show);
    let show = show.assert().success().get_output().stdout.clone();
    let show = String::from_utf8(show).expect("utf-8 show");
    assert!(details.starts_with(&show));

    let mut conflict = isolated_ghis_command();
    conflict.args(["profile", "list", "-d", "-j"]);
    configure(&mut conflict);
    conflict.assert().failure();
}

#[test]
fn profile_short_options_write_expected_fields() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let mut add = isolated_ghis_command();
    add.args([
        "profile",
        "add",
        "work",
        "-H",
        "github.example.test",
        "-l",
        "alice-work",
        "-n",
        "Alice Work",
        "-e",
        "alice@work.example",
        "-d",
        "公司项目",
    ]);
    for (key, value) in xdg_environment(&temp) {
        add.env(key, value);
    }
    add.assert().success();

    let mut show = isolated_ghis_command();
    show.args(["profile", "show", "work", "-j"]);
    for (key, value) in xdg_environment(&temp) {
        show.env(key, value);
    }
    show.assert()
        .success()
        .stdout(predicate::str::contains(
            "\"host\": \"github.example.test\"",
        ))
        .stdout(predicate::str::contains("\"login\": \"alice-work\""))
        .stdout(predicate::str::contains("\"git_name\": \"Alice Work\""))
        .stdout(predicate::str::contains(
            "\"git_email\": \"alice@work.example\"",
        ))
        .stdout(predicate::str::contains("\"description\": \"公司项目\""));
}

#[test]
fn status_shows_only_profile_and_description() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let config = temp.path().join("config/ghis/config.toml");
    let mut contents = fs::read_to_string(&config).expect("config");
    contents.push_str("description = \"个人开源项目\"\n");
    fs::write(&config, contents).expect("update config");

    let mut command = isolated_ghis_command();
    command.current_dir(temp.path()).arg("status");
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command
        .assert()
        .success()
        .stdout("当前 Profile：personal\n  个人开源项目\n")
        .stdout(predicate::str::contains(temp.path().display().to_string()).not())
        .stdout(predicate::str::contains("Alice").not())
        .stdout(predicate::str::contains("alice@example.test").not());
}

#[test]
fn status_json_redacts_inline_signing_material_and_key_paths() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let directory = temp.path().join("config/ghis");
    fs::create_dir_all(&directory).expect("config directory");
    let config = directory.join("config.toml");
    let inline_key = "key::ssh-ed25519 AAAASTATUSSECRET private status comment";
    fs::write(
        &config,
        format!(
            r#"version = 1

[behavior]
default_profile = "work"

[profiles.work]
host = "github.com"
login = "worker"
git_name = "Work"
git_email = "work@example.test"

[profiles.work.signing]
enabled = true
signing_key = {inline_key:?}
"#
        ),
    )
    .expect("config");

    let run = || {
        let mut command = isolated_ghis_command();
        command.current_dir(temp.path()).args(["status", "--json"]);
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.output().expect("run status JSON")
    };

    let output = run();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status JSON");
    assert_eq!(report["signing"]["key"], "inline:ssh-ed25519");
    let rendered = String::from_utf8_lossy(&output.stdout);
    assert!(!rendered.contains("AAAASTATUSSECRET"));
    assert!(!rendered.contains("private status comment"));
    assert!(!rendered.contains("key::"));

    let sensitive_path = "/home/private/account/secrets/signing-key.pub";
    let contents = fs::read_to_string(&config).expect("read config");
    fs::write(&config, contents.replace(inline_key, sensitive_path)).expect("replace signing key");
    let output = run();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status JSON");
    assert_eq!(report["signing"]["key"], "<签名公钥路径已隐藏>");
    assert!(!String::from_utf8_lossy(&output.stdout).contains(sensitive_path));
}

#[test]
fn status_redacted_json_preserves_shape_and_identity_but_hides_paths_and_controls() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let repository = temp.path().join("repo-\u{1b}[31m-status-\u{7}");
    fs::create_dir_all(&repository).expect("repository");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .unwrap()
            .success()
    );

    let run = |args: &[&str]| {
        let mut command = isolated_ghis_command();
        command.current_dir(&repository).args(args);
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.output().expect("run status")
    };
    let default = run(&["status", "--json"]);
    let redacted = run(&["status", "--redacted"]);
    assert!(default.status.success() && redacted.status.success());
    let default: serde_json::Value = serde_json::from_slice(&default.stdout).unwrap();
    let redacted_value = assert_share_safe_json(&redacted.stdout, temp.path());
    assert_same_json_shape(&default, &redacted_value);
    assert_eq!(redacted_value["schema_version"], default["schema_version"]);
    assert_eq!(redacted_value["profile"], "personal");
    assert_eq!(redacted_value["forge"]["host"], "github.com");
    assert_eq!(redacted_value["forge"]["login"], "alice");
    // The report names the forge a Profile targets, which may not be GitHub;
    // a key called `github` would be wrong for every other host.
    assert!(
        redacted_value.get("github").is_none(),
        "the GitHub-only key came back: {redacted_value}"
    );
    assert_eq!(redacted_value["repository"], "<路径已隐藏>");
}

#[test]
fn doctor_redacted_json_preserves_statuses_and_fingerprints_but_hides_environment_details() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let repository = temp.path().join("repo-doctor");
    fs::create_dir_all(&repository).expect("repository");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .unwrap()
            .success()
    );
    let socket = temp.path().join("agent-\u{1b}[2J-\u{7}.sock");

    let run = |args: &[&str]| {
        let mut command = isolated_ghis_command();
        command
            .current_dir(&repository)
            .args(args)
            .env("SSH_AUTH_SOCK", &socket);
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.output().expect("run doctor")
    };
    let default = run(&["doctor", "--json"]);
    let redacted = run(&["doctor", "--redacted"]);
    assert!(default.status.success() && redacted.status.success());
    let default: serde_json::Value = serde_json::from_slice(&default.stdout).unwrap();
    let redacted_value = assert_share_safe_json(&redacted.stdout, temp.path());
    assert_same_json_shape(&default, &redacted_value);
    assert_eq!(redacted_value["schema_version"], default["schema_version"]);
    assert_eq!(redacted_value["profile"], "personal");
    assert_eq!(redacted_value["repository"], "<路径已隐藏>");
    assert!(
        redacted_value["findings"]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|finding| {
                finding.get("layer").is_some()
                    && finding.get("code").is_some()
                    && finding.get("severity").is_some()
            })
    );
    assert!(
        redacted_value["repairs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|repair| { repair.get("kind").is_some() })
    );
}

#[test]
fn check_redacted_json_preserves_operation_summary_and_repairs_but_hides_config_origins() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let repository = temp.path().join("repo-\u{1b}[3J-check-\u{7}");
    fs::create_dir_all(&repository).expect("repository");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&repository)
            .args(["config", "--local", "user.email", "wrong@example.test"])
            .status()
            .unwrap()
            .success()
    );

    let run = |args: &[&str]| {
        let mut command = isolated_ghis_command();
        command.current_dir(&repository).args(args);
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.output().expect("run check")
    };
    let default = run(&["check", "--operation", "git", "--json", "--", "commit"]);
    let redacted = run(&["check", "--operation", "git", "--redacted", "--", "commit"]);
    assert!(matches!(default.status.code(), Some(0 | 1)));
    assert_eq!(default.status.code(), redacted.status.code());
    let default: serde_json::Value = serde_json::from_slice(&default.stdout).unwrap();
    let redacted_value = assert_share_safe_json(&redacted.stdout, temp.path());
    assert_same_json_shape(&default, &redacted_value);
    assert_eq!(redacted_value["schema_version"], default["schema_version"]);
    assert_eq!(
        redacted_value["operation_summary"],
        default["operation_summary"]
    );
    assert!(
        redacted_value["findings"]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|finding| {
                finding.get("layer").is_some()
                    && finding.get("code").is_some()
                    && finding.get("severity").is_some()
            })
    );
    assert!(
        redacted_value["repairs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|repair| { repair.get("kind").is_some() })
    );
}

#[test]
fn check_does_not_block_a_local_commit_on_a_stale_https_helper() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let repository = temp.path().join("repo-check-stale-helper");
    fs::create_dir_all(&repository).expect("repository");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&repository)
            .args([
                "config",
                "--local",
                "credential.https://github.com.helper",
                "!'/nonexistent-machine/bin/ghis' --config '/nonexistent-machine/ghis.toml' credential-helper",
            ])
            .status()
            .unwrap()
            .success()
    );

    let mut command = isolated_ghis_command();
    command
        .current_dir(&repository)
        .args(["check", "--operation", "git", "--json", "--", "commit"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null");
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    for key in [
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
    ] {
        command.env_remove(key);
    }
    let output = command.output().expect("run check");
    assert!(
        output.status.success(),
        "check must not fail on an HTTPS-only helper for a local commit: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["findings"]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|finding| finding["code"] != "helper_target")
    );
}

#[test]
fn prompt_is_compact_read_only_and_preserves_resolution_precedence() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let repository = temp.path().join("repository");
    let rule_directory = temp.path().join("prompt-rule-cwd");
    fs::create_dir_all(&rule_directory).expect("rule directory");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .expect("git init")
            .success()
    );
    assert!(
        Command::new("git")
            .args(["config", "--local", "ghis.profile", "bound"])
            .current_dir(&repository)
            .status()
            .expect("set repository binding")
            .success()
    );

    let config_directory = temp.path().join("config/ghis");
    fs::create_dir_all(&config_directory).expect("config directory");
    let config = config_directory.join("config.toml");
    fs::write(
        &config,
        r#"version = 1

[behavior]
default_profile = "default"

[profiles.default]
host = "github.com"
login = "default"
git_name = "Default"
git_email = "default@example.test"

[profiles.bound]
host = "github.com"
login = "bound"
git_name = "Bound"
git_email = "bound@example.test"

[profiles.rule]
host = "github.com"
login = "rule"
git_name = "Rule"
git_email = "rule@example.test"

[[rules]]
id = "low-priority"
profile = "default"
priority = 10
cwd = "*prompt-rule-cwd*"

[[rules]]
id = "high-priority"
profile = "rule"
priority = 20
cwd = "*prompt-rule-cwd*"
"#,
    )
    .expect("config");
    let repository_config_before =
        fs::read(repository.join(".git/config")).expect("repository config");
    let before = fs::read(&config).expect("read config before prompt");

    let run_prompt = |cwd: &Path, args: &[&str], environment_profile: Option<&str>| {
        let mut command = isolated_ghis_command();
        command
            .current_dir(cwd)
            .args(args)
            .env("CI", "true")
            .env("GH_TOKEN", "CANARY_DIR_ENV_TOKEN");
        if let Some(profile) = environment_profile {
            command.env("GHIS_PROFILE", profile);
        }
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.output().expect("run prompt")
    };
    let assert_prompt = |output: std::process::Output, profile: Option<&str>, source: &str| {
        assert_eq!(
            output.status.code(),
            Some(if profile.is_some() { 0 } else { 1 })
        );
        let rendered = String::from_utf8_lossy(&output.stdout);
        assert!(!rendered.contains("CANARY_DIR_ENV_TOKEN"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("CANARY_DIR_ENV_TOKEN"));
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("prompt JSON");
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["profile"], profile.unwrap_or_default());
        assert_eq!(value["resolution_source"], source);
    };

    assert_prompt(
        run_prompt(&repository, &["prompt"], None),
        Some("bound"),
        "repository-binding",
    );
    let profile_only = run_prompt(&repository, &["prompt", "--format", "profile"], None);
    assert_eq!(profile_only.status.code(), Some(0));
    assert_eq!(profile_only.stdout, b"bound\n");
    assert!(profile_only.stderr.is_empty());
    assert_prompt(
        run_prompt(&rule_directory, &["prompt"], None),
        Some("rule"),
        "rule",
    );
    assert_prompt(
        run_prompt(temp.path(), &["prompt"], None),
        Some("default"),
        "default",
    );
    assert_prompt(
        run_prompt(&repository, &["--profile", "default", "prompt"], None),
        Some("default"),
        "explicit",
    );
    assert_prompt(
        run_prompt(
            &repository,
            &["--profile", "bound", "prompt"],
            Some("default"),
        ),
        Some("bound"),
        "explicit",
    );
    assert_prompt(
        run_prompt(&repository, &["prompt"], Some("default")),
        Some("default"),
        "explicit",
    );
    assert_prompt(
        run_prompt(&rule_directory, &["prompt"], Some("default")),
        Some("default"),
        "explicit",
    );

    let unresolved = run_prompt(
        &repository,
        &["--profile", "missing", "prompt", "--format", "profile"],
        None,
    );
    assert_eq!(unresolved.status.code(), Some(1));
    assert!(
        unresolved.stdout.is_empty(),
        "unresolved profile output must be empty"
    );
    assert!(
        unresolved.stderr.is_empty(),
        "prompt must not print resolution warnings"
    );
    assert_eq!(fs::read(&config).expect("read config after prompt"), before);
    assert_eq!(
        fs::read(repository.join(".git/config")).expect("repository config after prompt"),
        repository_config_before
    );
    assert!(
        !temp.path().join("cache").exists(),
        "prompt created cache state"
    );
    assert!(
        !temp.path().join("state").exists(),
        "prompt created state files"
    );
}

#[test]
fn diagnostic_json_uses_shared_schema_version() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);

    let run = |args: &[&str]| {
        let mut command = isolated_ghis_command();
        command.current_dir(temp.path()).args(args);
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.output().expect("run ghis")
    };

    let status = run(&["status", "--json"]);
    assert!(status.status.success());
    let status_report: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status JSON");
    assert_eq!(
        status_report["schema_version"],
        serde_json::Value::from(ghis::SCHEMA_VERSION)
    );

    let check = run(&["check", "--operation", "git", "--json", "--", "status"]);
    assert!(matches!(check.status.code(), Some(0 | 1)));
    let check_report: serde_json::Value =
        serde_json::from_slice(&check.stdout).expect("check JSON");
    assert_eq!(
        check_report["schema_version"],
        serde_json::Value::from(ghis::SCHEMA_VERSION)
    );

    let cases = [
        ("git", "status", "status"),
        ("git", "commit", "commit"),
        ("git", "push", "push"),
        ("gh", "repo", "repo"),
    ];
    let mut summaries = Vec::new();
    for (operation, arg, expected_command) in cases {
        let output = run(&[
            "check",
            "--operation",
            operation,
            "--json",
            "--",
            arg,
            "--message",
            "super-secret-token",
            "https://user:password@example.test/private",
        ]);
        assert!(matches!(output.status.code(), Some(0 | 1)));
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("check JSON");
        assert_eq!(report["operation_summary"]["target"], operation);
        assert_eq!(report["operation_summary"]["command"], expected_command);
        assert!(report["operation_summary"]["sensitive_arguments_redacted"] == true);
        let json = String::from_utf8_lossy(&output.stdout);
        assert!(!json.contains("super-secret-token"));
        assert!(!json.contains("user:password@example.test"));
        summaries.push(report["operation_summary"].clone());
    }
    assert!(summaries.windows(2).all(|pair| pair[0] != pair[1]));
}

#[test]
fn prompt_profile_format_rejects_control_characters_but_json_escapes_them() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let config_directory = temp.path().join("config/ghis");
    fs::create_dir_all(&config_directory).expect("config directory");
    let safe = "safe profile 日本語";
    let newline = format!("line{}break", char::from(10));
    let escape = format!("escape{}sequence", char::from(27));
    let tab = format!("tab{}separated", char::from(9));
    let profile = |login: &str| ghis::config::Profile {
        host: "github.com".into(),
        login: login.into(),
        git_name: "Prompt Test".into(),
        git_email: "prompt@example.test".into(),
        ..ghis::config::Profile::default()
    };
    let mut config = Config::default();
    for (id, login) in [
        (safe, "safe"),
        (newline.as_str(), "newline"),
        (escape.as_str(), "escape"),
        (tab.as_str(), "tab"),
    ] {
        config.profiles.insert(id.into(), profile(login));
    }
    config
        .save(config_directory.join("config.toml"))
        .expect("config");

    let run_prompt = |profile: &str, profile_only: bool| {
        let mut command = isolated_ghis_command();
        command
            .current_dir(temp.path())
            .args(["--profile", profile, "prompt"]);
        if profile_only {
            command.args(["--format", "profile"]);
        }
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.output().expect("run prompt")
    };

    let safe_output = run_prompt(safe, true);
    assert_eq!(safe_output.status.code(), Some(0));
    assert_eq!(safe_output.stdout, format!("{safe}\n").as_bytes());
    assert!(safe_output.stderr.is_empty());

    for profile in ["line\nbreak", "escape\u{1b}sequence", "tab\tseparated"] {
        let profile_output = run_prompt(profile, true);
        assert_eq!(profile_output.status.code(), Some(2));
        assert!(
            profile_output.stdout.is_empty(),
            "profile format wrote an unsafe id: {profile:?}"
        );
        assert!(String::from_utf8_lossy(&profile_output.stderr).contains("control characters"));

        let json_output = run_prompt(profile, false);
        assert_eq!(json_output.status.code(), Some(0));
        assert!(!json_output.stdout.contains(&0x1b));
        assert!(!json_output.stdout.contains(&b'\t'));
        let json: serde_json::Value =
            serde_json::from_slice(&json_output.stdout).expect("safe prompt JSON");
        assert_eq!(json["profile"], profile);
        assert_eq!(json["resolution_source"], "explicit");
    }
}

#[test]
fn bare_command_defaults_to_status() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);

    let run = |args: &[&str]| {
        let mut command = isolated_ghis_command();
        command.current_dir(temp.path()).args(args);
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.output().expect("run ghis")
    };

    let bare = run(&[]);
    let status = run(&["status"]);
    assert_eq!(bare.status, status.status);
    assert_eq!(bare.stdout, status.stdout);
    assert_eq!(bare.stderr, status.stderr);
}

#[test]
fn gh_wrapper_selects_exact_account_and_clears_inherited_tokens() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    let trace = temp.path().join("trace");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
if [ "$1" = auth ] && [ "$2" = token ]; then
  printf 'lookup:%s\n' "$*" >> "$FAKE_GH_TRACE"
  if [ -z "${GH_TOKEN+x}" ] && [ -z "${GITHUB_TOKEN+x}" ] && [ -z "${GH_HOST+x}" ]; then
    printf 'lookup-env-cleared\n' >> "$FAKE_GH_TRACE"
  fi
  printf 'selected-token\n'
  exit 0
fi
printf 'run:%s\n' "$*" >> "$FAKE_GH_TRACE"
if [ "$GH_TOKEN" = selected-token ] && [ "$GH_HOST" = github.com ]; then
  printf 'selected-account-ok\n'
else
  printf 'wrong-account\n'
  exit 41
fi
if [ -z "${GITHUB_TOKEN+x}" ]; then
  printf 'inherited-token-cleared\n'
fi
"#,
    );

    let mut command = isolated_ghis_command();
    command
        .current_dir(temp.path())
        .args(["gh", "--", "api", "user"])
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &trace)
        .env("GH_TOKEN", "wrong-inherited-token")
        .env("GITHUB_TOKEN", "another-wrong-token");
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command
        .assert()
        .success()
        .stdout(predicate::str::contains("selected-account-ok"))
        .stdout(predicate::str::contains("inherited-token-cleared"))
        .stdout(predicate::str::contains("selected-token").not());

    let trace = fs::read_to_string(trace).expect("trace");
    assert!(trace.contains("lookup:auth token --hostname github.com --user alice"));
    assert!(trace.contains("lookup-env-cleared"));
    assert!(trace.contains("run:api user"));
    assert!(!trace.contains("selected-token"));
    assert!(!trace.contains("wrong-inherited-token"));
}

#[test]
fn unresolved_fail_blocks_gh_commands_that_cannot_be_proven_read_only() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let directory = temp.path().join("config/ghis");
    fs::create_dir_all(&directory).expect("config directory");
    fs::write(
        directory.join("config.toml"),
        r#"version = 1

[behavior]
unresolved = "fail"

[profiles.alice]
host = "git.company.test"
login = "alice"
git_name = "Alice"
git_email = "alice@example.test"
"#,
    )
    .expect("config");

    let repository = temp.path().join("repo");
    fs::create_dir_all(&repository).expect("repository directory");
    let git = |arguments: &[&str]| {
        assert!(
            Command::new("git")
                .args(arguments)
                .current_dir(&repository)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .expect("git")
                .success(),
            "git {arguments:?}"
        );
    };
    git(&["init", "-q"]);
    git(&[
        "remote",
        "add",
        "origin",
        "https://git.example.com/acme/repo.git",
    ]);

    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    let trace = temp.path().join("trace");
    write_executable(
        &bin.join("gh"),
        "#!/bin/sh\nprintf 'run:%s\\n' \"$*\" >> \"$FAKE_GH_TRACE\"\n",
    );

    let run = |arguments: &[&str]| {
        let mut command = isolated_ghis_command();
        command
            .current_dir(&repository)
            .args(arguments)
            .env("PATH", prepend_path(&bin))
            .env("FAKE_GH_TRACE", &trace);
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.output().expect("run ghis")
    };

    for blocked in [
        vec![
            "gh",
            "--",
            "--repo",
            "owner/repo",
            "pr",
            "create",
            "--title",
            "x",
        ],
        vec!["gh", "--", "secret", "set", "NAME"],
    ] {
        let output = run(&blocked);
        assert!(
            !output.status.success(),
            "{blocked:?} must stop: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("unresolved=fail"),
            "{blocked:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!trace.exists(), "{blocked:?} must not execute gh");
    }

    let allowed = run(&["gh", "--", "version"]);
    assert!(
        allowed.status.success(),
        "a proven read-only command must still run: {}",
        String::from_utf8_lossy(&allowed.stderr)
    );
    assert!(trace.exists(), "the read-only command must reach gh");
}

#[test]
fn enterprise_gh_wrapper_uses_the_enterprise_token_variable() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let directory = temp.path().join("config/ghis");
    fs::create_dir_all(&directory).expect("config directory");
    fs::write(
        directory.join("config.toml"),
        r#"version = 1

[behavior]
default_profile = "enterprise"

[profiles.enterprise]
host = "git.company.test"
login = "alice"
git_name = "Alice Enterprise"
git_email = "alice@company.test"
"#,
    )
    .expect("enterprise config");
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
if [ "$1" = auth ] && [ "$2" = token ]; then
  [ -z "${GH_TOKEN+x}" ] || exit 61
  [ -z "${GH_ENTERPRISE_TOKEN+x}" ] || exit 62
  printf 'enterprise-token\n'
  exit 0
fi
[ "$GH_HOST" = git.company.test ] || exit 63
[ "$GH_ENTERPRISE_TOKEN" = enterprise-token ] || exit 64
[ -z "${GH_TOKEN+x}" ] || exit 65
[ -z "${GITHUB_TOKEN+x}" ] || exit 66
[ -z "${GITHUB_ENTERPRISE_TOKEN+x}" ] || exit 67
printf 'enterprise-account-ok\n'
"#,
    );

    let mut command = isolated_ghis_command();
    command
        .current_dir(temp.path())
        .args(["gh", "--", "api", "user"])
        .env("PATH", prepend_path(&bin))
        .env("GH_TOKEN", "wrong-cloud-token")
        .env("GH_ENTERPRISE_TOKEN", "wrong-enterprise-token")
        .env("GITHUB_TOKEN", "wrong-github-token")
        .env("GITHUB_ENTERPRISE_TOKEN", "wrong-github-enterprise-token");
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command
        .assert()
        .success()
        .stdout("enterprise-account-ok\n")
        .stdout(predicate::str::contains("enterprise-token").not());
}

#[test]
fn gh_wrapper_rejects_an_explicit_cross_host_target_before_token_lookup() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    let trace = temp.path().join("gh.trace");
    write_executable(
        &bin.join("gh"),
        "#!/bin/sh\nprintf 'called\\n' > \"$FAKE_GH_TRACE\"\nexit 70\n",
    );

    let mut command = isolated_ghis_command();
    command
        .current_dir(temp.path())
        .args(["gh", "--", "api", "--hostname", "other.example", "user"])
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &trace);
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command.assert().failure().stderr(predicate::str::contains(
        "与当前 Profile 主机 github.com 不一致",
    ));
    assert!(
        !trace.exists(),
        "gh ran before the target host was validated"
    );

    let mut positional = isolated_ghis_command();
    positional
        .current_dir(temp.path())
        .args([
            "gh",
            "--",
            "repo",
            "clone",
            "https://other.example/acme/project",
        ])
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &trace);
    for (key, value) in xdg_environment(&temp) {
        positional.env(key, value);
    }
    positional
        .assert()
        .failure()
        .stderr(predicate::str::contains("仓库位置参数"));
    assert!(
        !trace.exists(),
        "gh ran before its repository URL was validated"
    );

    let mut item_url = isolated_ghis_command();
    item_url
        .current_dir(temp.path())
        .args([
            "gh",
            "--",
            "pr",
            "view",
            "--comments",
            "https://other.example/acme/project/pull/12",
        ])
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &trace);
    for (key, value) in xdg_environment(&temp) {
        item_url.env(key, value);
    }
    item_url
        .assert()
        .failure()
        .stderr(predicate::str::contains("Pull Request URL"));
    assert!(
        !trace.exists(),
        "gh ran before its pull request URL was validated"
    );

    for args in [
        vec!["repo", "view", "--web", "other.example/acme/project"],
        vec!["pr", "revert", "https://other.example/acme/project/pull/12"],
        vec!["issue", "transfer", "1", "other.example/acme/destination"],
        vec![
            "repo",
            "sync",
            "acme/destination",
            "--source=other.example/acme/source",
        ],
    ] {
        let mut guarded = isolated_ghis_command();
        guarded
            .current_dir(temp.path())
            .arg("gh")
            .arg("--")
            .args(args)
            .env("PATH", prepend_path(&bin))
            .env("FAKE_GH_TRACE", &trace);
        for (key, value) in xdg_environment(&temp) {
            guarded.env(key, value);
        }
        guarded.assert().failure();
        assert!(!trace.exists(), "gh ran before every target was validated");
    }

    let mut body_url = isolated_ghis_command();
    body_url
        .current_dir(temp.path())
        .args([
            "gh",
            "--",
            "pr",
            "comment",
            "1",
            "--body",
            "https://github.com/acme/other/pull/2",
        ])
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &trace)
        .env("GH_REPO", "other.example/acme/project");
    for (key, value) in xdg_environment(&temp) {
        body_url.env(key, value);
    }
    body_url
        .assert()
        .failure()
        .stderr(predicate::str::contains("GH_REPO"));
    assert!(
        !trace.exists(),
        "a body URL must not hide the effective GH_REPO host"
    );
}

#[test]
fn gh_wrapper_rejects_ambiguous_and_cross_host_targets_before_token_lookup() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    let trace = temp.path().join("gh.trace");
    write_executable(
        &bin.join("gh"),
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$FAKE_GH_TRACE\"\nexit 70\n",
    );

    for args in [
        vec!["repo", "edit", "--template", "other.example/acme/project"],
        vec!["repo", "fork", "--remote", "other.example/acme/project"],
        vec![
            "repo",
            "view",
            "--unknown-option",
            "other.example/acme/project",
        ],
        vec![
            "issue",
            "edit",
            "1",
            "--add-blocked-by",
            "https://other.example/acme/project/issues/2",
        ],
        vec![
            "issue",
            "edit",
            "1",
            "--add-sub-issue",
            "https://github.com/acme/project/issues/2,https://other.example/acme/project/issues/3",
        ],
        vec!["issue", "view", "https://other.example/acme/project/pull/4"],
        vec![
            "gist",
            "clone",
            "https://gist.other.example/alice/0123456789abcdef",
        ],
        vec!["my-custom-alias"],
        vec!["my-custom-extension", "run"],
        vec!["extension", "exec", "my-custom-extension"],
    ] {
        let mut command = isolated_ghis_command();
        command
            .current_dir(temp.path())
            .arg("gh")
            .arg("--")
            .args(args)
            .env("PATH", prepend_path(&bin))
            .env("FAKE_GH_TRACE", &trace)
            .env_remove("GH_REPO");
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.assert().failure();
        assert!(!trace.exists(), "目标校验完成前不应查询 token 或执行 gh");
    }
}

#[test]
fn gh_wrapper_accepts_known_flags_without_misreading_content_as_targets() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    let trace = temp.path().join("gh.trace");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
if [ "$1" = auth ] && [ "$2" = token ]; then
  printf 'lookup:%s\n' "$*" >> "$FAKE_GH_TRACE"
  printf 'selected-token\n'
  exit 0
fi
printf 'run:%s repo=%s\n' "$*" "${GH_REPO-<unset>}" >> "$FAKE_GH_TRACE"
[ "$GH_TOKEN" = selected-token ] || exit 71
[ "$GH_HOST" = github.com ] || exit 72
"#,
    );

    for args in [
        vec![
            "gist",
            "view",
            "--filename",
            "notes.txt",
            "https://gist.github.com/alice/0123456789abcdef",
        ],
        vec![
            "gist",
            "create",
            "--desc",
            "https://other.example/acme/project/pull/1",
            "notes.txt",
        ],
        vec!["browse", "--branch", "-Rgithub.com/not/a-selector"],
        vec!["repo", "edit", "--template", "github.com/acme/project"],
        vec!["repo", "fork", "--remote", "github.com/acme/project"],
        vec!["alias", "list"],
    ] {
        let mut command = isolated_ghis_command();
        command
            .current_dir(temp.path())
            .arg("gh")
            .arg("--")
            .args(args)
            .env("PATH", prepend_path(&bin))
            .env("FAKE_GH_TRACE", &trace)
            .env_remove("GH_REPO");
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.assert().success();
    }

    let mut body = isolated_ghis_command();
    body.current_dir(temp.path())
        .args([
            "gh",
            "--",
            "pr",
            "comment",
            "1",
            "--body",
            "https://other.example/acme/project/pull/2",
        ])
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &trace)
        .env("GH_REPO", "github.com/acme/project");
    for (key, value) in xdg_environment(&temp) {
        body.env(key, value);
    }
    body.assert().success();

    let trace = fs::read_to_string(trace).expect("gh trace");
    assert_eq!(trace.matches("lookup:auth token").count(), 7);
    assert!(trace.contains(
        "run:pr comment 1 --body https://other.example/acme/project/pull/2 repo=github.com/acme/project"
    ));
    assert!(trace.contains("run:browse --branch -Rgithub.com/not/a-selector repo=<unset>"));
}

#[test]
fn explicit_gh_target_overrides_a_different_current_remote() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let repository = temp.path().join("repository");
    fs::create_dir_all(&repository).expect("repository directory");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repository)
            .status()
            .expect("git init")
            .success()
    );
    assert!(
        Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://enterprise.example/acme/project.git",
            ])
            .current_dir(&repository)
            .status()
            .expect("git remote")
            .success()
    );

    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    let trace = temp.path().join("gh.trace");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_GH_TRACE"
if [ "$1" = auth ] && [ "$2" = token ]; then
  printf 'selected-token\n'
  exit 0
fi
[ "$GH_HOST" = github.com ] || exit 71
[ "$GH_TOKEN" = selected-token ] || exit 72
[ -z "${GH_REPO+x}" ] || exit 73
"#,
    );

    for args in [
        vec!["api", "--hostname=github.com", "user"],
        vec![
            "pr",
            "view",
            "--comments",
            "https://github.com/acme/project/pull/12",
        ],
    ] {
        let mut command = isolated_ghis_command();
        command
            .current_dir(&repository)
            .arg("gh")
            .arg("--")
            .args(args)
            .env("PATH", prepend_path(&bin))
            .env("FAKE_GH_TRACE", &trace)
            .env("GH_REPO", "enterprise.example/acme/project");
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.assert().success();
    }

    let trace = fs::read_to_string(trace).expect("gh trace");
    assert_eq!(
        trace
            .lines()
            .filter(|line| line.starts_with("auth token "))
            .count(),
        2
    );
    assert!(trace.contains("api --hostname=github.com user"));
    assert!(trace.contains("https://github.com/acme/project/pull/12"));
}

#[test]
fn gh_repository_context_uses_fetch_url_instead_of_pushurl() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let repository = temp.path().join("repository");
    fs::create_dir_all(&repository).expect("repository directory");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repository)
            .status()
            .expect("git init")
            .success()
    );
    assert!(
        Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://github.com/acme/project.git",
            ])
            .current_dir(&repository)
            .status()
            .expect("git remote add")
            .success()
    );
    assert!(
        Command::new("git")
            .args([
                "remote",
                "set-url",
                "--push",
                "origin",
                "https://enterprise.example/acme/project.git",
            ])
            .current_dir(&repository)
            .status()
            .expect("git remote pushurl")
            .success()
    );

    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    let trace = temp.path().join("gh.trace");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_GH_TRACE"
if [ "$1" = auth ] && [ "$2" = token ]; then
  printf 'selected-token\n'
  exit 0
fi
[ "$GH_HOST" = github.com ] || exit 71
[ "$GH_TOKEN" = selected-token ] || exit 72
[ "$*" = "pr list" ] || exit 73
"#,
    );

    let mut command = isolated_ghis_command();
    command
        .current_dir(&repository)
        .args(["gh", "--", "pr", "list"])
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &trace);
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command
        .assert()
        .success()
        .stderr(predicate::str::contains("GHIS Profile:").not());

    let trace_contents = fs::read_to_string(&trace).expect("gh trace");
    assert!(trace_contents.contains("auth token --hostname github.com --user alice"));
    assert!(trace_contents.lines().any(|line| line == "pr list"));

    assert!(
        Command::new("git")
            .args([
                "remote",
                "set-url",
                "origin",
                "https://enterprise.example/acme/project.git",
            ])
            .current_dir(&repository)
            .status()
            .expect("replace fetch URL")
            .success()
    );
    fs::remove_file(&trace).expect("clear gh trace");
    let mut mismatched = isolated_ghis_command();
    mismatched
        .current_dir(&repository)
        .args(["gh", "--", "pr", "list"])
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &trace);
    for (key, value) in xdg_environment(&temp) {
        mismatched.env(key, value);
    }
    mismatched
        .assert()
        .failure()
        .stderr(predicate::str::contains("当前仓库 remote"));
    assert!(!trace.exists(), "cross-host remote reached token lookup");
}

#[test]
fn gh_explicit_targets_select_non_default_profiles_outside_git() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let config_directory = temp.path().join("config/ghis");
    fs::create_dir_all(&config_directory).expect("config directory");
    fs::write(
        config_directory.join("config.toml"),
        r#"version = 1

[behavior]
default_profile = "personal"

[profiles.personal]
host = "github.com"
login = "personal"
git_name = "Personal"
git_email = "personal@example.test"

[profiles.acme]
host = "github.com"
login = "acme"
git_name = "Acme"
git_email = "acme@example.test"

[profiles.enterprise]
host = "git.example.test"
login = "platform"
git_name = "Platform"
git_email = "platform@example.test"

[[rules]]
id = "enterprise-owner"
profile = "enterprise"
priority = 100
host = "git.example.test"
owner = "platform"
"#,
    )
    .expect("config");
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    let trace = temp.path().join("gh.trace");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
printf '%s host=%s repo=%s\n' "$*" "${GH_HOST-}" "${GH_REPO-}" >> "$FAKE_GH_TRACE"
case "$*" in
  "auth token --hostname github.com --user acme") printf 'acme-token\n'; exit 0 ;;
  "auth token --hostname github.com --user personal") printf 'personal-token\n'; exit 0 ;;
  "auth token --hostname git.example.test --user platform") printf 'enterprise-token\n'; exit 0 ;;
esac
case "$GH_HOST" in github.com|git.example.test) exit 0 ;; *) exit 91 ;; esac
"#,
    );

    let cases = [
        (vec!["repo", "view", "--repo", "acme/project"], None),
        (
            vec!["pr", "view", "https://github.com/acme/project/pull/7"],
            None,
        ),
        (
            vec![
                "issue",
                "view",
                "https://git.example.test/platform/app/issues/9",
            ],
            None,
        ),
        (vec!["pr", "list"], Some("git.example.test/platform/app")),
    ];
    for (args, gh_repo) in cases {
        let mut command = isolated_ghis_command();
        command
            .current_dir("/tmp")
            .arg("gh")
            .arg("--")
            .args(args)
            .env("PATH", prepend_path(&bin))
            .env("FAKE_GH_TRACE", &trace);
        if let Some(repo) = gh_repo {
            command.env("GH_REPO", repo);
        } else {
            command.env_remove("GH_REPO");
        }
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.assert().success();
    }
    let trace = fs::read_to_string(trace).expect("trace");
    assert!(trace.contains("--user acme"));
    assert!(trace.contains("--user platform"));
    assert!(!trace.contains("--user personal"));
}

#[test]
fn gh_content_operands_keep_the_repository_binding() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let config_directory = temp.path().join("config/ghis");
    fs::create_dir_all(&config_directory).expect("config directory");
    fs::write(
        config_directory.join("config.toml"),
        r#"version = 1

[behavior]
default_profile = "personal"

[profiles.personal]
host = "github.com"
login = "personal"
git_name = "Personal"
git_email = "personal@example.test"

[profiles.work]
host = "github.com"
login = "work-user"
git_name = "Work"
git_email = "work@example.test"
"#,
    )
    .expect("config");
    let repository = temp.path().join("repository");
    fs::create_dir_all(&repository).expect("repository directory");
    for args in [
        &["init", "-q"][..],
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/project.git",
        ],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(&repository)
                .status()
                .expect("git")
                .success()
        );
    }
    let mut bind = isolated_ghis_command();
    bind.current_dir(&repository).args(["use", "work"]);
    for (key, value) in xdg_environment(&temp) {
        bind.env(key, value);
    }
    bind.assert().success();

    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    let trace = temp.path().join("gh.trace");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
case "$*" in
  "auth token --hostname github.com --user work-user") printf 'work-token\n'; exit 0 ;;
  "auth token --hostname github.com --user personal") printf 'personal-token\n'; exit 0 ;;
esac
printf '%s token=%s\n' "$*" "${GH_TOKEN-}" >> "$FAKE_GH_TRACE"
[ "$GH_TOKEN" = work-token ] || exit 81
"#,
    );

    for args in [
        vec!["api", "repos/acme/project"],
        vec!["release", "upload", "v1", "dist/linux/ghis.tar.gz"],
    ] {
        let mut command = isolated_ghis_command();
        command
            .current_dir(&repository)
            .arg("gh")
            .arg("--")
            .args(&args)
            .env("PATH", prepend_path(&bin))
            .env("FAKE_GH_TRACE", &trace)
            .env_remove("GH_REPO");
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.assert().success();
    }
    let trace = fs::read_to_string(trace).expect("trace");
    assert!(trace.contains("api repos/acme/project token=work-token"));
    assert!(trace.contains("release upload v1 dist/linux/ghis.tar.gz token=work-token"));
}

#[test]
fn gh_project_commands_use_the_profile_token() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    let trace = temp.path().join("gh.trace");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
case "$*" in
  "auth token --hostname github.com --user alice") printf 'selected-token\n'; exit 0 ;;
esac
printf '%s host=%s token=%s\n' "$*" "${GH_HOST-}" "${GH_TOKEN-}" >> "$FAKE_GH_TRACE"
[ "$GH_HOST" = github.com ] || exit 91
[ "$GH_TOKEN" = selected-token ] || exit 92
[ -z "${GH_REPO+x}" ] || exit 93
"#,
    );

    for args in [
        vec!["project", "list", "--owner", "@me"],
        vec!["project", "item-list", "1", "--owner", "@me"],
    ] {
        let mut command = isolated_ghis_command();
        command
            .current_dir(temp.path())
            .arg("gh")
            .arg("--")
            .args(&args)
            .env("PATH", prepend_path(&bin))
            .env("FAKE_GH_TRACE", &trace)
            .env("GH_TOKEN", "inherited-token")
            .env("GH_REPO", "other.example/acme/project");
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.assert().success();
    }
    let trace = fs::read_to_string(trace).expect("trace");
    assert!(trace.contains("project list --owner @me host=github.com token=selected-token"));
    assert!(trace.contains("project item-list 1 --owner @me host=github.com token=selected-token"));
}

#[test]
fn gh_attestation_commands_use_the_profile_token() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    let trace = temp.path().join("gh.trace");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
case "$*" in
  "auth token --hostname github.com --user alice") printf 'selected-token\n'; exit 0 ;;
esac
printf '%s token=%s\n' "$*" "${GH_TOKEN-}" >> "$FAKE_GH_TRACE"
[ "$GH_TOKEN" = selected-token ] || exit 82
"#,
    );

    let mut command = isolated_ghis_command();
    command
        .current_dir(temp.path())
        .args([
            "gh",
            "--",
            "attestation",
            "verify",
            "dist/linux/ghis.tar.gz",
            "--owner",
            "acme",
        ])
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &trace);
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command.assert().success();
    let trace = fs::read_to_string(trace).expect("trace");
    assert!(
        trace.contains(
            "attestation verify dist/linux/ghis.tar.gz --owner acme token=selected-token"
        )
    );
}

#[test]
fn gh_auth_keyring_commands_run_without_token_injection() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    let trace = temp.path().join("gh.trace");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
printf '%s host=%s\n' "$*" "${GH_HOST-}" >> "$FAKE_GH_TRACE"
case "$*" in
  "auth token"*) exit 61 ;;
esac
[ -z "${GH_TOKEN+x}" ] || exit 71
[ -z "${GITHUB_TOKEN+x}" ] || exit 72
[ -z "${GH_ENTERPRISE_TOKEN+x}" ] || exit 73
[ -z "${GITHUB_ENTERPRISE_TOKEN+x}" ] || exit 74
[ "$GH_HOST" = github.com ] || exit 75
"#,
    );

    let mut command = isolated_ghis_command();
    command
        .current_dir(temp.path())
        .args(["gh", "--", "auth", "login", "--hostname", "github.com"])
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &trace)
        .env("GH_TOKEN", "leaked-token")
        .env("GITHUB_TOKEN", "leaked-token")
        .env("GH_ENTERPRISE_TOKEN", "leaked-token")
        .env("GITHUB_ENTERPRISE_TOKEN", "leaked-token");
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command.assert().success();
    let trace = fs::read_to_string(trace).expect("trace");
    assert_eq!(trace, "auth login --hostname github.com host=github.com\n");
}

#[test]
fn gh_auth_refresh_requires_the_active_profile_account() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
printf '%s host=%s\n' "$*" "${GH_HOST-}" >> "$FAKE_GH_TRACE"
case "$*" in
  "auth status --json hosts --hostname github.com")
    printf '{"hosts":{"github.com":[{"host":"github.com","login":"alice","active":false,"state":"success"},{"host":"github.com","login":"%s","active":true,"state":"success"}]}}\n' "${FAKE_GH_ACTIVE}"
    exit 0 ;;
  "auth refresh"*)
    [ -z "${GH_TOKEN+x}" ] || exit 71
    exit 0 ;;
esac
exit 62
"#,
    );

    let other = temp.path().join("gh-other.trace");
    let mut command = isolated_ghis_command();
    command
        .current_dir(temp.path())
        .args(["gh", "--", "auth", "refresh", "-s", "project"])
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &other)
        .env("FAKE_GH_ACTIVE", "someone-else");
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command
        .assert()
        .failure()
        .stderr(predicate::str::contains("与当前 Profile 的 alice 不一致"));
    let trace = fs::read_to_string(&other).expect("trace");
    assert!(
        !trace.contains("auth refresh"),
        "refresh must not run for another account: {trace}"
    );

    let matching = temp.path().join("gh-matching.trace");
    let mut command = isolated_ghis_command();
    command
        .current_dir(temp.path())
        .args(["gh", "--", "auth", "refresh", "-s", "project"])
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &matching)
        .env("FAKE_GH_ACTIVE", "alice");
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command.assert().success();
    let trace = fs::read_to_string(&matching).expect("trace");
    assert!(trace.contains("auth refresh -s project host=github.com"));
}

#[test]
fn gh_auth_logout_requires_the_profile_account() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
printf '%s host=%s\n' "$*" "${GH_HOST-}" >> "$FAKE_GH_TRACE"
case "$*" in
  "auth status --json hosts --hostname github.com")
    printf '{"hosts":{"github.com":[{"host":"github.com","login":"alice","active":false,"state":"success"},{"host":"github.com","login":"%s","active":true,"state":"success"}]}}\n' "${FAKE_GH_ACTIVE}"
    exit 0 ;;
  "auth logout"*)
    [ -z "${GH_TOKEN+x}" ] || exit 71
    exit 0 ;;
esac
exit 62
"#,
    );

    let run = |arguments: &[&str], active: &str, trace: &Path| {
        let mut command = isolated_ghis_command();
        command
            .current_dir(temp.path())
            .arg("gh")
            .arg("--")
            .args(arguments)
            .env("PATH", prepend_path(&bin))
            .env("FAKE_GH_TRACE", trace)
            .env("FAKE_GH_ACTIVE", active);
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.output().expect("run ghis")
    };

    let other = temp.path().join("gh-other.trace");
    let output = run(&["auth", "logout"], "someone-else", &other);
    assert!(
        !output.status.success(),
        "logout must stop for another active account"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("与当前 Profile 的 alice 不一致"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let trace = fs::read_to_string(&other).expect("trace");
    assert!(!trace.contains("auth logout"), "{trace}");

    let matching = temp.path().join("gh-matching.trace");
    let output = run(&["auth", "logout"], "alice", &matching);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let trace = fs::read_to_string(&matching).expect("trace");
    assert!(trace.contains("auth logout host=github.com"), "{trace}");

    let explicit_other = temp.path().join("gh-explicit-other.trace");
    let output = run(
        &["auth", "logout", "--user", "someone-else"],
        "alice",
        &explicit_other,
    );
    assert!(
        !output.status.success(),
        "logout must not target another account"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("只操作所选 Profile"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !fs::read_to_string(&explicit_other)
            .unwrap_or_default()
            .contains("auth logout")
    );

    let explicit_profile = temp.path().join("gh-explicit-profile.trace");
    let output = run(
        &["auth", "logout", "-u", "alice"],
        "someone-else",
        &explicit_profile,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let trace = fs::read_to_string(&explicit_profile).expect("trace");
    assert!(
        trace.contains("auth logout -u alice host=github.com"),
        "{trace}"
    );
}

#[test]
fn gh_version_and_auth_status_do_not_require_a_profile_token() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    let trace = temp.path().join("gh.trace");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_GH_TRACE"
case "$*" in
  "auth token --hostname github.com --user alice") exit 70 ;;
  "--version") printf 'gh version test\n' ;;
  "auth status") printf 'github.com\n  Logged in to github.com account alice\n' ;;
  *) exit 62 ;;
esac
"#,
    );

    for arguments in [
        vec!["gh", "--", "--version"],
        vec!["gh", "--", "auth", "status"],
    ] {
        let mut command = isolated_ghis_command();
        command
            .current_dir(temp.path())
            .args(&arguments)
            .env("PATH", prepend_path(&bin))
            .env("FAKE_GH_TRACE", &trace);
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.assert().success().stdout(
            predicate::str::contains("version test").or(predicate::str::contains("github.com")),
        );
    }
    let trace = fs::read_to_string(trace).expect("trace");
    assert!(
        !trace.contains("auth token"),
        "commands that never authenticate must not resolve a token: {trace}"
    );
}

#[test]
fn cwd_rules_select_profiles_from_non_git_directories() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let matching = temp.path().join("home/discussions/topic");
    let outside = temp.path().join("home/other/topic");
    fs::create_dir_all(&matching).expect("matching directory");
    fs::create_dir_all(&outside).expect("outside directory");
    let config_directory = temp.path().join("config/ghis");
    fs::create_dir_all(&config_directory).expect("config directory");
    fs::write(
        config_directory.join("config.toml"),
        r#"version = 1

[behavior]
default_profile = "personal"

[profiles.personal]
host = "github.com"
login = "personal"
git_name = "Personal"
git_email = "personal@example.test"

[profiles.work]
host = "github.com"
login = "work"
git_name = "Work"
git_email = "work@example.test"

[[rules]]
id = "discussion-directory"
profile = "work"
priority = 100
cwd = "~/discussions/**"
"#,
    )
    .expect("config");
    let bin = temp.path().join("bin");
    let trace = temp.path().join("gh.trace");
    fs::create_dir_all(&bin).expect("bin directory");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_GH_TRACE"
case "$*" in
  "auth token --hostname github.com --user work") printf 'work-token\n'; exit 0 ;;
  "auth token --hostname github.com --user personal") printf 'personal-token\n'; exit 0 ;;
  "issue list --repo acme/project")
    [ "$GH_HOST" = github.com ] || exit 71
    [ "$GH_TOKEN" = work-token ] || [ "$GH_TOKEN" = personal-token ] || exit 72
    exit 0
    ;;
  *) exit 73 ;;
esac
"#,
    );

    let mut matching_command = isolated_ghis_command();
    matching_command
        .current_dir(&matching)
        .args(["gh", "--", "issue", "list", "--repo", "acme/project"])
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &trace);
    for (key, value) in xdg_environment(&temp) {
        matching_command.env(key, value);
    }
    matching_command.assert().success();
    assert!(
        fs::read_to_string(&trace)
            .expect("matching gh trace")
            .contains("auth token --hostname github.com --user work")
    );

    fs::remove_file(&trace).expect("clear matching trace");
    let mut outside_command = isolated_ghis_command();
    outside_command
        .current_dir(&outside)
        .args(["gh", "--", "issue", "list", "--repo", "acme/project"])
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &trace);
    for (key, value) in xdg_environment(&temp) {
        outside_command.env(key, value);
    }
    outside_command.assert().success();
    assert!(
        fs::read_to_string(&trace)
            .expect("outside gh trace")
            .contains("auth token --hostname github.com --user personal")
    );
}

#[test]
fn rule_cli_adds_and_lists_cwd_conditions() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let config_directory = temp.path().join("config/ghis");
    fs::create_dir_all(&config_directory).expect("config directory");
    fs::write(
        config_directory.join("config.toml"),
        r#"version = 1

[profiles.work]
host = "github.com"
login = "work"
git_name = "Work"
git_email = "work@example.test"
"#,
    )
    .expect("config");

    let mut add = isolated_ghis_command();
    add.args([
        "rule",
        "add",
        "discussion-directory",
        "--profile",
        "work",
        "--priority",
        "50",
        "--cwd",
        "~/discussions/**",
    ]);
    for (key, value) in xdg_environment(&temp) {
        add.env(key, value);
    }
    add.assert().success();

    let mut list = isolated_ghis_command();
    list.args(["rule", "list"]);
    for (key, value) in xdg_environment(&temp) {
        list.env(key, value);
    }
    list.assert()
        .success()
        .stdout(predicate::str::contains("工作目录：~/discussions/**"));

    let mut json = isolated_ghis_command();
    json.args(["rule", "list", "--json"]);
    for (key, value) in xdg_environment(&temp) {
        json.env(key, value);
    }
    json.assert()
        .success()
        .stdout(predicate::str::contains("\"cwd\": \"~/discussions/**\""));
}

#[test]
fn explicit_profile_still_precedes_gh_target_and_number_only_does_not_guess() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    let trace = temp.path().join("gh.trace");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_GH_TRACE"
if [ "$1" = auth ] && [ "$2" = token ]; then printf 'token\n'; exit 0; fi
exit 0
"#,
    );
    let mut command = isolated_ghis_command();
    command
        .current_dir("/tmp")
        .args([
            "--profile",
            "personal",
            "gh",
            "--",
            "pr",
            "view",
            "https://github.com/other/project/pull/1",
        ])
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &trace);
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command.assert().success();
    assert!(fs::read_to_string(&trace).unwrap().contains("--user alice"));

    fs::remove_file(&trace).unwrap();
    let mut number = isolated_ghis_command();
    number
        .current_dir("/tmp")
        .args(["gh", "--", "pr", "view", "7"])
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &trace);
    for (key, value) in xdg_environment(&temp) {
        number.env(key, value);
    }
    number.assert().success();
    assert!(fs::read_to_string(&trace).unwrap().contains("--user alice"));
}

#[test]
fn relative_git_c_is_forwarded_only_once() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let repository = temp.path().join("repo");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .expect("git init")
            .success()
    );

    let mut command = isolated_ghis_command();
    command
        .current_dir(temp.path())
        .args(["git", "--", "-C", "repo", "status", "--short"]);
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command.assert().success().stdout("");
}

#[test]
fn caller_identity_config_still_overrides_the_profile_fragment() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);

    let mut command = isolated_ghis_command();
    command.current_dir(temp.path()).args([
        "git",
        "--",
        "-c",
        "user.name=Command Identity",
        "config",
        "user.name",
    ]);
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command.assert().success().stdout("Command Identity\n");
}

#[test]
fn git_version_options_keep_injected_config_before_the_option_terminator() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let mut direct = isolated_ghis_command();
    direct
        .current_dir(temp.path())
        .args(["git", "--", "--version"]);
    for (key, value) in xdg_environment(&temp) {
        direct.env(key, value);
    }
    direct
        .assert()
        .success()
        .stdout(predicate::str::starts_with("git version "));

    let init = temp.path().join("init.zsh");
    fs::write(&init, ghis::shell::zsh_init_script("ghis")).expect("init script");
    let binary = assert_cmd::cargo::cargo_bin!("ghis");
    let mut wrapped = Command::new("zsh");
    wrapped
        .args([
            "-f",
            "-c",
            "source \"$GHIS_TEST_INIT\"; unfunction _ghis_dispatch _ghis_chpwd 2>/dev/null || true; git --version",
        ])
        .current_dir(&temp)
        .env("GHIS_TEST_INIT", &init)
        .env(
            "PATH",
            prepend_path(binary.parent().expect("binary directory")),
        )
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for (key, value) in xdg_environment(&temp) {
        wrapped.env(key, value);
    }
    clear_ghis_environment(&mut wrapped);
    let output = wrapped.output().expect("run wrapped git version");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("git version "));
}

#[test]
fn chpwd_status_is_disabled_without_repository_probe_by_default() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let mut command = isolated_ghis_command();
    command.args(["status", "--shell"]);
    command.current_dir(temp.path());
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command
        .assert()
        .success()
        .stdout(predicate::str::contains("GHIS_CHPWD_ENABLED=0"))
        .stdout(predicate::str::contains("GHIS_REPO_PROFILE=''"));
}

#[test]
fn chpwd_status_reports_non_authoritative_profile_when_enabled() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo directory");
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .expect("git init");
    assert!(init.success());
    let config_dir = temp.path().join("config/ghis");
    fs::create_dir_all(&config_dir).expect("config directory");
    fs::write(
        config_dir.join("config.toml"),
        "version = 1\n[behavior]\ndefault_profile = \"personal\"\ndisplay_profile_on_chpwd = true\n[profiles.personal]\nhost = \"github.com\"\nlogin = \"alice\"\ngit_name = \"Alice\"\ngit_email = \"alice@example.test\"\n",
    )
    .expect("config");

    let mut command = isolated_ghis_command();
    command.args(["status", "--shell"]);
    command.current_dir(&repo);
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command
        .assert()
        .success()
        .stdout(predicate::str::contains("GHIS_CHPWD_ENABLED=1"))
        .stdout(predicate::str::contains("GHIS_REPO_PROFILE='personal'"))
        .stdout(predicate::str::contains("GHIS_REPO_ROOT="))
        .stdout(predicate::str::contains("GHIS_PROFILE=").not());
}

#[test]
fn zsh_chpwd_is_silent_without_a_terminal_and_still_refreshes_profile() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo directory");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("git init")
            .success()
    );
    let config_dir = temp.path().join("config/ghis");
    fs::create_dir_all(&config_dir).expect("config directory");
    fs::write(
        config_dir.join("config.toml"),
        "version = 1\n[behavior]\ndefault_profile = \"personal\"\ndisplay_profile_on_chpwd = true\n[profiles.personal]\nhost = \"github.com\"\nlogin = \"alice\"\ngit_name = \"Alice\"\ngit_email = \"alice@example.test\"\n",
    )
    .expect("config");
    let init = temp.path().join("init.zsh");
    let ghis_bin = assert_cmd::cargo::cargo_bin!("ghis");
    fs::write(
        &init,
        ghis::shell::zsh_init_script(&ghis_bin.to_string_lossy()),
    )
    .expect("init script");

    let mut command = Command::new("zsh");
    command
        .args([
            "-f",
            "-c",
            "source \"$1\"; cd \"$2\"; print -r -- \"repo=$GHIS_REPO_PROFILE authoritative=${GHIS_PROFILE-unset}\"",
            "zsh",
        ])
        .arg(&init)
        .arg(&repo)
        .current_dir(temp.path());
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    clear_ghis_environment(&mut command);
    let output = command.output().expect("run zsh chpwd hook");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.matches("GHIS Profile: personal").count(),
        0,
        "non-terminal stdout contained an informational banner: {stdout}"
    );
    assert!(
        stdout.contains("repo=personal authoritative=unset"),
        "{stdout}"
    );
}

#[test]
fn zsh_chpwd_displays_profile_when_stdout_is_a_terminal() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo directory");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("git init")
            .success()
    );
    let config_dir = temp.path().join("config/ghis");
    fs::create_dir_all(&config_dir).expect("config directory");
    fs::write(
        config_dir.join("config.toml"),
        "version = 1\n[behavior]\ndefault_profile = \"personal\"\ndisplay_profile_on_chpwd = true\n[profiles.personal]\nhost = \"github.com\"\nlogin = \"alice\"\ngit_name = \"Alice\"\ngit_email = \"alice@example.test\"\n",
    )
    .expect("config");
    let init = temp.path().join("init.zsh");
    let ghis_bin = assert_cmd::cargo::cargo_bin!("ghis");
    fs::write(
        &init,
        ghis::shell::zsh_init_script(&ghis_bin.to_string_lossy()),
    )
    .expect("init script");

    let zsh_script = format!(
        "source {}; cd {}; print -r -- 'state='$GHIS_REPO_PROFILE",
        ghis::shell::shell_quote(&init.to_string_lossy()),
        ghis::shell::shell_quote(&repo.to_string_lossy()),
    );
    let shell_command = format!("zsh -f -c {}", ghis::shell::shell_quote(&zsh_script),);
    let mut command = pseudo_terminal_shell(&shell_command);
    command.current_dir(temp.path());
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    clear_ghis_environment(&mut command);
    let output = command.output().expect("run zsh chpwd hook in terminal");
    assert!(
        output.status.success(),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.matches("GHIS Profile: personal").count(),
        1,
        "terminal stdout did not contain exactly one banner: {stdout}"
    );
    assert!(stdout.contains("state=personal"), "{stdout}");
}

#[test]
fn git_wrapper_banner_follows_stderr_terminal_not_stdout() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo directory");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("git init")
            .success()
    );
    write_default_profile(&temp);
    let init = temp.path().join("init.zsh");
    let ghis_bin = assert_cmd::cargo::cargo_bin!("ghis");
    fs::write(
        &init,
        ghis::shell::zsh_init_script(&ghis_bin.to_string_lossy()),
    )
    .expect("init script");

    // The informational banner targets stderr, so it must survive a redirected
    // stdout but stay silent when stderr is redirected away from the terminal.
    for (redirect, expect_banner) in [("1>/dev/null", true), ("2>/dev/null", false)] {
        let zsh_script = format!(
            "source {}; cd {}; git commit --allow-empty --no-verify -m t {redirect}",
            ghis::shell::shell_quote(&init.to_string_lossy()),
            ghis::shell::shell_quote(&repo.to_string_lossy()),
        );
        let shell_command = format!("zsh -f -c {}", ghis::shell::shell_quote(&zsh_script));
        let mut command = pseudo_terminal_shell(&shell_command);
        command.current_dir(temp.path());
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        clear_ghis_environment(&mut command);
        let output = command
            .output()
            .expect("run wrapped git commit in terminal");
        assert!(
            output.status.success(),
            "redirect={redirect} stdout: {} stderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let transcript = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            transcript.contains("GHIS Profile: personal"),
            expect_banner,
            "redirect={redirect} transcript: {transcript}"
        );
    }
}

#[test]
fn generated_zsh_wrapper_is_valid_and_preserves_git_exit_status() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let output = isolated_ghis_command()
        .args(["shell", "init", "zsh"])
        .output()
        .expect("generate init");
    assert!(output.status.success());
    let init = temp.path().join("init.zsh");
    fs::write(&init, output.stdout).expect("init script");

    let mut syntax = Command::new("zsh");
    clear_ghis_environment(&mut syntax);
    assert!(
        syntax
            .args(["-n"])
            .arg(&init)
            .status()
            .expect("zsh syntax")
            .success()
    );

    let bin = assert_cmd::cargo::cargo_bin!("ghis");
    let binary_dir = bin.parent().expect("binary directory");
    let mut command = Command::new("zsh");
    command
        .args([
            "-f",
            "-c",
            "source \"$1\"; git definitely-not-a-command",
            "zsh",
        ])
        .arg(&init)
        .current_dir(temp.path())
        .env("PATH", prepend_path(binary_dir))
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    clear_ghis_environment(&mut command);
    let status = command.status().expect("run wrapper");
    assert_eq!(status.code(), Some(1));
}

#[test]
fn codex_wrapper_routes_direct_launch_and_allows_explicit_bypass() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let fake_bin = temp.path().join("fake-bin");
    fs::create_dir_all(&fake_bin).expect("fake bin");
    let trace = temp.path().join("codex-trace");
    write_executable(
        &fake_bin.join("codex"),
        r#"#!/bin/sh
printf '%s\n' "$@" > "$CODEX_TRACE"
"#,
    );
    let init = temp.path().join("init.zsh");
    let ghis_bin = assert_cmd::cargo::cargo_bin!("ghis");
    fs::write(
        &init,
        ghis::shell::zsh_init_script(&ghis_bin.to_string_lossy()),
    )
    .expect("init");
    let path = std::env::join_paths(std::iter::once(fake_bin.clone()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("PATH");
    let mut command = Command::new("zsh");
    command
        .args(["-f", "-c", "source \"$GHIS_TEST_INIT\"; codex --model test"])
        .current_dir(temp.path())
        .env("GHIS_TEST_INIT", &init)
        .env("CODEX_TRACE", &trace)
        .env("PATH", &path);
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    clear_ghis_environment(&mut command);
    assert!(command.status().expect("run wrapped codex").success());
    let arguments = fs::read_to_string(&trace).expect("trace");
    assert!(
        arguments.contains("developer_instructions=ghis session context"),
        "unexpected Codex argv: {arguments:?}"
    );
    assert!(
        arguments.contains("shell_environment_policy.set.PATH="),
        "unexpected Codex argv: {arguments:?}"
    );
    assert!(
        arguments.contains("--model\ntest"),
        "unexpected Codex argv: {arguments:?}"
    );

    let mut bypass = Command::new("zsh");
    bypass
        .args([
            "-f",
            "-c",
            "source \"$GHIS_TEST_INIT\"; GHIS_BYPASS=1 codex --model raw",
        ])
        .current_dir(temp.path())
        .env("GHIS_TEST_INIT", &init)
        .env("CODEX_TRACE", &trace)
        .env("PATH", path);
    clear_ghis_environment(&mut bypass);
    assert!(bypass.status().expect("run bypassed codex").success());
    assert_eq!(fs::read_to_string(trace).expect("trace"), "--model\nraw\n");
}

#[test]
fn zsh_wrapper_preserves_tty_and_sigint_status() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let tty_trace = temp.path().join("tty-trace");
    let fake_bin = temp.path().join("fake-bin");
    fs::create_dir_all(&fake_bin).expect("fake bin");
    write_executable(
        &fake_bin.join("git"),
        r#"#!/bin/sh
if [ "${1:-}" = tty-probe ]; then
  if [ -t 0 ] && [ -t 1 ]; then
    printf 'tty-ok\n' > "$GHIS_TTY_TRACE"
  else
    printf 'tty-lost\n' > "$GHIS_TTY_TRACE"
    exit 72
  fi
  kill -INT "$$"
  exit 99
fi
exec "$GHIS_REAL_GIT" "$@"
"#,
    );
    let init = temp.path().join("init.zsh");
    fs::write(&init, ghis::shell::zsh_init_script("ghis")).expect("init");
    let probe = temp.path().join("probe.zsh");
    fs::write(
        &probe,
        format!(
            "source {}\ngit tty-probe\n",
            ghis::shell::shell_quote(&init.to_string_lossy())
        ),
    )
    .expect("probe");
    let ghis_bin = assert_cmd::cargo::cargo_bin!("ghis");
    let binary_dir = ghis_bin.parent().unwrap();
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        [fake_bin.as_path(), binary_dir]
            .into_iter()
            .map(Path::to_path_buf)
            .chain(std::env::split_paths(&inherited)),
    )
    .unwrap();
    let real_git = std::env::var_os("GHIS_TEST_REAL_GIT").unwrap_or_else(|| {
        std::env::split_paths(&inherited)
            .map(|directory| directory.join("git"))
            .find(|candidate| candidate.is_file())
            .expect("real git in PATH")
            .into_os_string()
    });
    let mut command = Command::new("zsh");
    command.arg("-f").arg(&probe);
    command
        .current_dir(temp.path())
        .env("PATH", path)
        .env("GHIS_REAL_GIT", real_git)
        .env("GHIS_TTY_TRACE", &tty_trace)
        .env("HOME", temp.path().join("home"))
        .env("XDG_CONFIG_HOME", temp.path().join("config"))
        .env("XDG_CACHE_HOME", temp.path().join("cache"))
        .env("XDG_STATE_HOME", temp.path().join("state"));
    clear_ghis_environment(&mut command);
    let status = run_in_pseudo_terminal(&mut command).expect("run wrapper in a pseudo-terminal");

    assert_eq!(status.code(), Some(130));
    assert_eq!(
        fs::read_to_string(tty_trace).expect("TTY trace"),
        "tty-ok\n"
    );
}

#[test]
fn bash_wrapper_preserves_tty_and_sigint_status() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let tty_trace = temp.path().join("tty-trace");
    let fake_bin = temp.path().join("fake-bin");
    fs::create_dir_all(&fake_bin).expect("fake bin");
    write_executable(
        &fake_bin.join("git"),
        r#"#!/bin/sh
if [ "${1:-}" = tty-probe ]; then
  if [ -t 0 ] && [ -t 1 ]; then
    printf 'tty-ok\n' > "$GHIS_TTY_TRACE"
  else
    printf 'tty-lost\n' > "$GHIS_TTY_TRACE"
    exit 72
  fi
  kill -INT "$$"
  exit 99
fi
exec "$GHIS_REAL_GIT" "$@"
"#,
    );
    let init = temp.path().join("init.bash");
    fs::write(&init, ghis::shell::bash::bash_init_script("ghis")).expect("init");
    let ghis_bin = assert_cmd::cargo::cargo_bin!("ghis");
    let binary_dir = ghis_bin.parent().unwrap();
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        [fake_bin.as_path(), binary_dir]
            .into_iter()
            .map(Path::to_path_buf)
            .chain(std::env::split_paths(&inherited)),
    )
    .unwrap();
    let real_git = std::env::var_os("GHIS_TEST_REAL_GIT").unwrap_or_else(|| {
        std::env::split_paths(&inherited)
            .map(|directory| directory.join("git"))
            .find(|candidate| candidate.is_file())
            .expect("real git in PATH")
            .into_os_string()
    });
    let probe = temp.path().join("probe.bash");
    fs::write(&probe, "source \"$1\"\ngit tty-probe\n").expect("probe");
    let mut command = Command::new("bash");
    command
        .args(["--noprofile", "--norc", "-i"])
        .arg(&probe)
        .arg(&init)
        .current_dir(temp.path())
        .env("PATH", path)
        .env("GHIS_REAL_GIT", real_git)
        .env("GHIS_TTY_TRACE", &tty_trace)
        .env("HOME", temp.path().join("home"))
        .env("XDG_CONFIG_HOME", temp.path().join("config"))
        .env("XDG_CACHE_HOME", temp.path().join("cache"))
        .env("XDG_STATE_HOME", temp.path().join("state"));
    clear_ghis_environment(&mut command);
    let status =
        run_in_pseudo_terminal(&mut command).expect("run Bash wrapper in a pseudo-terminal");

    assert_eq!(status.code(), Some(130));
    assert_eq!(
        fs::read_to_string(tty_trace).expect("TTY trace"),
        "tty-ok\n"
    );
}

#[test]
fn agent_setup_claude_requires_confirmation_before_writing_settings() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let project = temp.path().join("project");
    fs::create_dir_all(&project).expect("project directory");
    let ghis_bin = assert_cmd::cargo::cargo_bin!("ghis");
    let invocation = format!(
        "{} agent setup claude --scope project --project {}",
        ghis::shell::shell_quote(&ghis_bin.to_string_lossy()),
        ghis::shell::shell_quote(&project.to_string_lossy())
    );
    let mut command = pseudo_terminal_shell(&invocation);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    clear_ghis_environment(&mut command);
    let mut child = command.spawn().expect("run setup in a pseudo-terminal");
    std::io::Write::write_all(child.stdin.as_mut().expect("stdin"), b"n\n").expect("decline setup");
    let output = child.wait_with_output().expect("wait for setup");

    assert!(output.status.success());
    let transcript = String::from_utf8_lossy(&output.stdout);
    assert!(
        transcript.contains("将更新 Claude Code 设置"),
        "{transcript}"
    );
    assert!(
        transcript.contains("已取消，未修改 Claude Code 设置。"),
        "{transcript}"
    );
    assert!(!project.join(".claude/settings.json").exists());
}

#[test]
fn claude_hook_only_skips_unchanged_prompts_in_the_same_session() {
    let temp = tempfile::tempdir().unwrap();
    write_default_profile(&temp);
    let hook = |event: &str, session: Option<&str>, cwd: &Path| {
        let input = serde_json::json!({
            "hook_event_name": event,
            "session_id": session,
            "cwd": cwd,
            "prompt": "CANARY_PROMPT",
        });
        let output = isolated_ghis_command()
            .envs(xdg_environment(&temp))
            .env_remove("SSH_AUTH_SOCK")
            .current_dir(temp.path())
            .args(["agent", "hook", "claude"])
            .write_stdin(input.to_string())
            .assert()
            .success();
        let stdout = &output.get_output().stdout;
        if stdout.is_empty() {
            return None;
        }
        let response: ghis::agent::claude::HookOutput = serde_json::from_slice(stdout).unwrap();
        assert_eq!(response.hook_specific_output.hook_event_name, event);
        Some(response.hook_specific_output.additional_context)
    };

    let cwd = temp.path();
    let session = Some("session-one");
    let prompt = "UserPromptSubmit";
    let initial = hook("SessionStart", session, cwd).unwrap();
    assert!(initial.contains("alice@example.test"));
    assert_eq!(hook(prompt, session, cwd), None);
    assert_eq!(
        hook(prompt, Some("session-two"), cwd).as_ref(),
        Some(&initial)
    );
    assert_eq!(hook(prompt, session, cwd), None);
    // 恢复、压缩后的 SessionStart 和每个子 Agent 都需要完整上下文。
    assert_eq!(hook("SessionStart", session, cwd).as_ref(), Some(&initial));
    let repo = cwd.join("repo");
    isolated_git_command()
        .envs(xdg_environment(&temp))
        .args(["init", "-q"])
        .arg(&repo)
        .assert()
        .success();
    for _ in 0..2 {
        assert!(
            hook("SubagentStart", session, &repo)
                .unwrap()
                .contains("state=git")
        );
    }
    assert_eq!(hook(prompt, session, cwd), None);
    assert!(hook(prompt, session, &repo).unwrap().contains("state=git"));
    assert_eq!(hook(prompt, session, &repo), None);
    assert_eq!(hook(prompt, session, cwd).as_ref(), Some(&initial));

    let cache = cwd
        .join("cache/ghis")
        .join(ghis::agent::claude::HOOK_CACHE_FILENAME);
    let lock = fs::File::options()
        .write(true)
        .open(cache.with_extension("json.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    assert!(hook(prompt, session, &repo).unwrap().contains("state=git"));
    drop(lock);
    assert_eq!(hook(prompt, session, cwd).as_ref(), Some(&initial));
    assert_eq!(hook(prompt, session, cwd), None);

    let config = cwd.join("config/ghis/config.toml");
    let changed = fs::read_to_string(&config)
        .unwrap()
        .replace("alice@", "new@");
    fs::write(config, changed).unwrap();
    assert!(
        hook(prompt, session, cwd)
            .unwrap()
            .contains("new@example.test")
    );
    assert_eq!(hook(prompt, session, cwd), None);
    for id in [None, Some(""), Some("   ")] {
        assert!(hook(prompt, id, cwd).is_some());
        assert!(hook(prompt, id, cwd).is_some());
    }
}

#[test]
fn agent_setup_claude_passes_the_selected_config_to_the_hook() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let config = temp.path().join("custom/identity.toml");
    fs::create_dir_all(config.parent().expect("config parent")).expect("config directory");
    fs::write(&config, "version = 1\n").expect("config");

    let mut setup = isolated_ghis_command();
    setup.args([
        "--config",
        config.to_str().expect("UTF-8 config path"),
        "agent",
        "setup",
        "claude",
        "--yes",
    ]);
    for (key, value) in xdg_environment(&temp) {
        setup.env(key, value);
    }
    setup.assert().success();

    let settings = temp.path().join("home/.claude/settings.json");
    let settings = fs::read_to_string(&settings).expect("settings file");
    let value: serde_json::Value = serde_json::from_str(&settings).expect("settings JSON");
    let command = value["hooks"]["SessionStart"]
        .as_array()
        .and_then(|entries| entries.first())
        .and_then(|entry| entry["hooks"].as_array())
        .and_then(|hooks| hooks.first())
        .and_then(|hook| hook["command"].as_str())
        .expect("SessionStart hook command");
    assert!(command.contains("--config"), "{command}");
    assert!(
        command.contains(config.to_str().expect("UTF-8 config path")),
        "{command}"
    );
}

#[test]
fn onboard_rejects_noninteractive_input_without_writing_config() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let mut command = isolated_ghis_command();
    command.arg("onboard").write_stdin("alice\n");
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command
        .assert()
        .failure()
        .stderr(predicate::str::contains("ghis onboard"));
    assert!(!temp.path().join("config").exists());
    assert!(!temp.path().join("cache").exists());
    assert!(!temp.path().join("state").exists());
}

#[test]
fn onboard_dynamic_prompt_supports_hjkl_text_and_keeps_terminal_local() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let fake_bin = temp.path().join("bin");
    let repository = temp.path().join("repo");
    fs::create_dir_all(&fake_bin).expect("fake bin");
    fs::create_dir_all(&repository).expect("repository");
    // The wizard installs the global Git baseline by default, and
    // `git config --global` cannot create a missing HOME.
    fs::create_dir_all(temp.path().join("home")).expect("home directory");
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
set -eu
case "$*" in
  'auth status --json hosts')
    printf '%s\n' '{"hosts":{"github.com":[{"host":"github.com","login":"alice","active":true,"state":"success"}]}}'
    ;;
  'auth token --hostname github.com --user alice') printf '%s\n' test-token ;;
  'api user') printf '%s\n' '{"id":12345,"login":"alice"}' ;;
  'api user/emails') printf '%s\n' '[{"email":"alice@example.test","primary":true,"verified":true}]' ;;
  *) printf 'unexpected gh args: %s\n' "$*" >&2; exit 64 ;;
esac
"#,
    );
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repository)
            .status()
            .expect("initialize repository")
            .success()
    );
    assert!(
        Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://github.com/alice/example.git",
            ])
            .current_dir(&repository)
            .status()
            .expect("add remote")
            .success()
    );

    let binary = assert_cmd::cargo::cargo_bin!("ghis");
    let child_command = format!(
        "{} onboard --repo {}",
        ghis::shell::shell_quote(&binary.to_string_lossy()),
        ghis::shell::shell_quote(&repository.to_string_lossy())
    );
    let mut command = pseudo_terminal_shell(&child_command);
    command
        .env("PATH", prepend_path(&fake_bin))
        .env("NO_COLOR", "1")
        .env("COLUMNS", "80")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    clear_ghis_environment(&mut command);
    let mut child = command.spawn().expect("spawn onboarding PTY");
    std::thread::sleep(std::time::Duration::from_millis(300));
    let mut stdin = child.stdin.take().expect("PTY stdin");
    std::io::Write::write_all(
        &mut stdin,
        b"\r\x7f\x7f\x7f\x7f\x7fpersonal\rHjkl User\r\rll",
    )
    .expect("drive onboarding");
    drop(stdin);
    let output = child.wait_with_output().expect("wait for onboarding");
    assert!(
        output.status.success(),
        "onboarding failed: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let transcript = String::from_utf8_lossy(&output.stdout);
    assert!(transcript.contains("ghis 初始设置"));
    assert!(transcript.contains("Hjkl User"));
    assert!(transcript.contains("✓ 已完成 ghis 初始设置"));
    assert!(transcript.contains("\x1b["));
    assert!(!transcript.contains("\x1b[J"));
    assert!(!transcript.contains("\x1b[2J"));
    assert!(!transcript.contains("\x1b[?1049h"));

    let config = Config::load(temp.path().join("config/ghis/config.toml")).expect("saved config");
    let profile = config.profiles.get("personal").expect("created profile");
    assert_eq!(profile.git_name, "Hjkl User");
    assert_eq!(profile.git_email, "12345+alice@users.noreply.github.com");
}

#[test]
fn setup_respects_zdotdir_and_requires_explicit_noninteractive_consent() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let home = temp.path().join("home");
    let zdotdir = temp.path().join("zsh-config");
    fs::create_dir_all(&home).expect("home directory");
    fs::create_dir_all(&zdotdir).expect("ZDOTDIR");
    fs::write(zdotdir.join(".zshrc"), "export EXISTING=1\n").expect("zshrc");

    let configure = |command: &mut AssertCommand| {
        command
            .env("HOME", &home)
            .env("ZDOTDIR", &zdotdir)
            .write_stdin("");
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
    };

    let mut refused = isolated_ghis_command();
    refused.args(["shell", "setup"]);
    configure(&mut refused);
    refused
        .assert()
        .failure()
        .stderr(predicate::str::contains("ghis shell setup --yes"));

    let mut setup = isolated_ghis_command();
    setup.args(["shell", "setup", "--yes"]);
    configure(&mut setup);
    setup.assert().success().stdout(predicate::str::contains(
        zdotdir.join(".zshrc").display().to_string(),
    ));

    let contents = fs::read_to_string(zdotdir.join(".zshrc")).expect("configured zshrc");
    assert!(contents.contains(ghis::shell::START_MARKER));
    assert!(!home.join(".zshrc").exists());

    let mut second = isolated_ghis_command();
    second.args(["shell", "setup", "--yes"]);
    configure(&mut second);
    second
        .assert()
        .success()
        .stdout(predicate::str::contains("无需更新"));

    let mut uninstall = isolated_ghis_command();
    uninstall.args(["shell", "uninstall"]);
    configure(&mut uninstall);
    uninstall.assert().success();
    assert_eq!(
        fs::read_to_string(zdotdir.join(".zshrc")).expect("uninstalled zshrc"),
        "export EXISTING=1\n"
    );
}

#[test]
fn teardown_dry_run_preserves_state_and_purge_removes_only_ghis_owned_data() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let environment = xdg_environment(&temp);
    let home = environment[0].1.clone();
    let repository = temp.path().join("repository");
    let repository_subdirectory = repository.join("nested");
    fs::create_dir_all(&home).expect("home directory");
    fs::write(home.join(".zshrc"), "export KEEP_ME=1\n").expect("zshrc");
    Command::new("git")
        .args(["init", "-q"])
        .arg(&repository)
        .status()
        .expect("git init");
    fs::create_dir_all(&repository_subdirectory).expect("repository subdirectory");

    let configure = |command: &mut AssertCommand| {
        // Ambient shell hints would override the login shell this test
        // controls, so implicit teardown must resolve through SHELL alone.
        command
            .current_dir(&repository)
            .env("SHELL", "/bin/zsh")
            .env_remove("ZDOTDIR")
            .env_remove("PSModulePath");
        for (key, value) in &environment {
            command.env(key, value);
        }
    };

    let mut setup = isolated_ghis_command();
    setup.args(["shell", "setup", "zsh", "--yes"]);
    configure(&mut setup);
    setup.assert().success();

    let mut add = isolated_ghis_command();
    add.args([
        "profile",
        "add",
        "teardown-test",
        "--login",
        "teardown-test",
        "--name",
        "Teardown Test",
        "--email",
        "teardown@example.test",
    ]);
    configure(&mut add);
    add.assert().success();

    let mut bind = isolated_ghis_command();
    bind.args(["use", "teardown-test"]);
    configure(&mut bind);
    bind.assert().success();

    let mut agent = isolated_ghis_command();
    agent.args(["agent", "setup", "claude", "--yes"]);
    configure(&mut agent);
    agent.assert().success();

    let mut hook = isolated_ghis_command();
    configure(&mut hook);
    hook.args(["agent", "hook", "claude"])
        .write_stdin(r#"{"hook_event_name":"SessionStart","session_id":"cleanup"}"#)
        .assert()
        .success();

    let mut project_agent = isolated_ghis_command();
    project_agent
        .args([
            "agent",
            "setup",
            "claude",
            "--scope",
            "project",
            "--project",
        ])
        .arg(&repository)
        .arg("--yes");
    configure(&mut project_agent);
    project_agent.assert().success();

    let config = environment[1].1.join("ghis/config.toml");
    let fragment = environment[1]
        .1
        .join("ghis/fragments/teardown-test.gitconfig");
    let zshrc = home.join(".zshrc");
    let settings = home.join(".claude/settings.json");
    let project_settings = repository.join(".claude/settings.local.json");
    let cache_directory = environment[2].1.join("ghis");
    let hook_cache = cache_directory.join(ghis::agent::claude::HOOK_CACHE_FILENAME);
    assert!(hook_cache.is_file());
    fs::File::create_new(cache_directory.join(ghis::agent::claude::HOOK_CACHE_INVALID)).unwrap();
    let state_directory = environment[3].1.join("ghis");
    assert!(config.is_file());
    assert!(fragment.is_file());
    assert!(settings.is_file());
    assert!(project_settings.is_file());

    let mut dry_run = isolated_ghis_command();
    dry_run.args(["teardown", "--dry-run", "--purge"]);
    configure(&mut dry_run);
    dry_run.current_dir(&repository_subdirectory);
    dry_run
        .assert()
        .success()
        .stdout(predicate::str::contains("将删除当前配置 namespace"));
    assert!(config.is_file());
    assert!(fragment.is_file());
    assert!(
        fs::read_to_string(&zshrc)
            .expect("zshrc after dry run")
            .contains(ghis::shell::START_MARKER)
    );

    let mut teardown = isolated_ghis_command();
    teardown.arg("teardown");
    configure(&mut teardown);
    teardown.current_dir(&repository_subdirectory);
    teardown.assert().success();
    assert_eq!(
        fs::read_to_string(&zshrc).expect("zshrc after teardown"),
        "export KEEP_ME=1\n"
    );
    assert!(config.is_file(), "default teardown must preserve config");
    assert!(
        hook_cache.is_file(),
        "default teardown must preserve the cache"
    );
    assert!(
        fragment.is_file(),
        "default teardown must preserve fragments"
    );
    let settings_text = fs::read_to_string(&settings).expect("settings after teardown");
    assert!(!settings_text.contains("ghis agent hook"));
    let project_settings_text =
        fs::read_to_string(&project_settings).expect("project settings after teardown");
    assert!(!project_settings_text.contains("ghis agent hook"));

    let profile = Command::new("git")
        .args(["config", "--local", "--get", "ghis.profile"])
        .current_dir(&repository)
        .output()
        .expect("read repository binding");
    assert!(!profile.status.success(), "teardown must unbind repository");

    let keep = environment[1].1.join("ghis/fragments/keep.txt");
    fs::write(&keep, "user-owned\n").expect("unmanaged fragment neighbor");
    let mut purge = isolated_ghis_command();
    purge.args(["teardown", "--purge", "--yes"]);
    configure(&mut purge);
    purge.current_dir(&repository_subdirectory);
    purge.assert().success();
    assert!(!config.exists());
    assert!(!fragment.exists());
    assert!(!cache_directory.exists());
    assert!(!state_directory.exists());
    assert!(
        keep.is_file(),
        "purge must preserve unknown neighboring files"
    );
    assert!(home.join(".zshrc.ghis.bak").is_file());
}

#[test]
fn teardown_purge_still_works_when_the_config_is_corrupt() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let config_directory = temp.path().join("config/ghis");
    fs::create_dir_all(&config_directory).expect("config directory");
    fs::write(
        config_directory.join("config.toml"),
        "this is not = [valid toml",
    )
    .expect("corrupt config");

    let mut teardown = isolated_ghis_command();
    teardown
        .current_dir(temp.path())
        .args(["teardown", "--purge", "--yes"]);
    for (key, value) in xdg_environment(&temp) {
        teardown.env(key, value);
    }
    teardown.assert().success();

    assert!(!config_directory.join("config.toml").exists());
    assert!(!temp.path().join("cache/ghis").exists());
    assert!(!temp.path().join("state/ghis").exists());
}

#[test]
fn teardown_excludes_concurrent_namespace_writers() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let environment = xdg_environment(&temp);
    let config_directory = environment[1].1.join("ghis");
    let namespace = format!(
        "{:x}",
        Sha256::digest(config_directory.as_os_str().as_encoded_bytes())
    );
    let runtime = temp.path().join("runtime");
    fs::create_dir_all(&runtime).expect("runtime directory");
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(runtime.join(format!("ghis-{namespace}.operation.lock")))
        .expect("operation lock");
    let mut lock = RwLock::new(lock_file);
    let guard = lock.write().expect("exclusive operation lock");

    let mut add = Command::new(assert_cmd::cargo::cargo_bin!("ghis"));
    add.current_dir(temp.path());
    add.args([
        "profile",
        "add",
        "blocked-writer",
        "--login",
        "blocked-writer",
        "--name",
        "Blocked Writer",
        "--email",
        "blocked@example.test",
    ]);
    for (key, value) in &environment {
        add.env(key, value);
    }
    clear_ghis_environment(&mut add);
    add.env("TMPDIR", &runtime);
    let mut child = add.spawn().expect("spawn blocked profile writer");
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        child.try_wait().expect("poll blocked writer").is_none(),
        "profile writer must wait while teardown owns the namespace lock"
    );
    drop(guard);
    assert!(child.wait().expect("wait for profile writer").success());

    let config = environment[1].1.join("ghis/config.toml");
    assert!(config.is_file());
    let read_guard = lock.read().expect("shared operation lock");
    let mut purge = Command::new(assert_cmd::cargo::cargo_bin!("ghis"));
    purge.current_dir(temp.path());
    purge.args(["teardown", "zsh", "--purge", "--yes"]);
    for (key, value) in &environment {
        purge.env(key, value);
    }
    purge.env("SHELL", "/bin/zsh").env("TMPDIR", &runtime);
    clear_ghis_environment(&mut purge);
    let mut child = purge.spawn().expect("spawn blocked teardown");
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        child.try_wait().expect("poll blocked teardown").is_none(),
        "teardown must wait for active namespace users"
    );
    drop(read_guard);
    assert!(child.wait().expect("wait for teardown").success());
    assert!(!config.exists());
}

#[test]
fn concurrent_profile_add_commands_keep_every_identity() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let binary = assert_cmd::cargo::cargo_bin!("ghis");
    let mut children = Vec::new();

    for index in 0..8 {
        let mut command = Command::new(binary);
        command
            .args([
                "profile",
                "add",
                &format!("profile-{index}"),
                "--login",
                &format!("user-{index}"),
                "--name",
                &format!("User {index}"),
                "--email",
                &format!("user-{index}@example.test"),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        clear_ghis_environment(&mut command);
        children.push(command.spawn().expect("spawn concurrent profile add"));
    }

    for child in children {
        let output = child.wait_with_output().expect("wait for profile add");
        assert!(
            output.status.success(),
            "profile add failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let config = Config::load(temp.path().join("config/ghis/config.toml")).expect("load config");
    assert_eq!(config.profiles.len(), 8);
    for index in 0..8 {
        assert!(config.profiles.contains_key(&format!("profile-{index}")));
        assert!(
            temp.path()
                .join(format!("config/ghis/fragments/profile-{index}.gitconfig"))
                .is_file()
        );
    }
}

#[test]
fn completion_treats_a_closed_stdout_as_success() {
    for shell in ["zsh", "bash", "fish", "powershell"] {
        let (closed_reader, writer) = UnixStream::pair().expect("unix stream pair");
        drop(closed_reader);
        let writer: OwnedFd = writer.into();

        let mut command = Command::new(assert_cmd::cargo::cargo_bin!("ghis"));
        clear_ghis_environment(&mut command);
        let status = command
            .args(["shell", "completion", shell])
            .stdout(Stdio::from(writer))
            .status()
            .expect("run completion with closed stdout");

        assert!(
            status.success(),
            "completion {shell} must ignore broken pipe"
        );
    }
}

#[test]
fn completion_rejects_unknown_shell_without_output() {
    let mut command = isolated_ghis_command();
    command.args(["shell", "completion", "nu"]);
    command
        .assert()
        .failure()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("未知 shell `nu`"));
}

#[test]
fn init_output_is_valid_when_piped_directly_to_zsh() {
    let mut command = Command::new("zsh");
    command
        .args([
            "-f",
            "-c",
            "setopt pipefail; \"$GHIS_TEST_BIN\" shell init zsh | command zsh -n",
        ])
        .env("GHIS_TEST_BIN", assert_cmd::cargo::cargo_bin!("ghis"));
    clear_ghis_environment(&mut command);
    let status = command.status().expect("pipe init into zsh");

    assert!(status.success());
}

#[test]
fn shell_commands_support_bash_and_reject_unknown_shells() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let home = temp.path().join("home");
    fs::create_dir_all(&home).expect("home directory");

    let configure = |command: &mut AssertCommand| {
        command
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .env("SHELL", "/usr/bin/zsh");
    };

    let mut setup = isolated_ghis_command();
    setup.args(["shell", "setup", "bash", "--yes"]);
    configure(&mut setup);
    setup.assert().success();
    let bashrc = home.join(".bashrc");
    assert!(
        fs::read_to_string(&bashrc)
            .expect("bashrc")
            .contains(ghis::shell::bash::START_MARKER)
    );

    let mut second = isolated_ghis_command();
    second.args(["shell", "setup", "bash", "--yes"]);
    configure(&mut second);
    second
        .assert()
        .success()
        .stdout(predicate::str::contains("无需更新"));

    let mut uninstall = isolated_ghis_command();
    uninstall.args(["shell", "uninstall", "bash"]);
    configure(&mut uninstall);
    uninstall.assert().success();
    assert!(
        !fs::read_to_string(&bashrc)
            .expect("bashrc")
            .contains(ghis::shell::bash::START_MARKER)
    );

    let mut unknown = isolated_ghis_command();
    unknown.args(["shell", "init", "nu"]);
    unknown
        .assert()
        .failure()
        .stderr(predicate::str::contains("未知 shell `nu`"));
}

#[test]
fn setup_print_keeps_the_zsh_rendering_without_writing_startup_files() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let home = temp.path().join("home");
    fs::create_dir_all(&home).expect("home directory");

    let mut command = isolated_ghis_command();
    command
        .args(["shell", "setup", "zsh", "--print"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", temp.path().join("config"));
    command
        .assert()
        .success()
        .stdout(predicate::str::contains("ghis_dispatch()"));
    assert!(!home.join(".zshrc").exists());
}

#[test]
fn fish_setup_and_uninstall_messages_name_the_actual_drop_in() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let home = temp.path().join("home");
    let config_home = temp.path().join("fish config");
    fs::create_dir_all(&home).expect("home directory");
    let drop_in = config_home.join("fish/conf.d/ghis.fish");

    let mut setup = isolated_ghis_command();
    setup
        .args(["shell", "setup", "fish", "--yes"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home);
    setup
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "fish 集成已安装：{}",
            drop_in.display()
        )))
        .stdout(predicate::str::contains("exec fish"));
    assert!(drop_in.is_file());
    assert!(!home.join(".zshrc").exists());

    let mut uninstall = isolated_ghis_command();
    uninstall
        .args(["shell", "uninstall", "fish"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home);
    uninstall
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "已从 {} 移除 ghis 管理的 fish 集成。",
            drop_in.display()
        )));
    assert!(!drop_in.exists());
}

#[test]
fn implicit_setup_and_uninstall_keep_zsh_without_environment_hints() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let home = temp.path().join("home");
    fs::create_dir_all(&home).expect("home directory");

    let configure = |command: &mut AssertCommand| {
        command
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .env_remove("SHELL")
            .env_remove("ZDOTDIR")
            .env_remove("PSModulePath");
    };

    let mut setup = isolated_ghis_command();
    setup.args(["shell", "setup", "--yes"]);
    configure(&mut setup);
    setup
        .assert()
        .success()
        .stdout(predicate::str::contains("zsh 集成"));
    let zshrc = home.join(".zshrc");
    assert!(
        fs::read_to_string(&zshrc)
            .expect("zshrc")
            .contains(ghis::shell::START_MARKER)
    );

    let mut uninstall = isolated_ghis_command();
    uninstall.args(["shell", "uninstall"]);
    configure(&mut uninstall);
    uninstall.assert().success();
    assert!(
        !fs::read_to_string(&zshrc)
            .expect("zshrc")
            .contains(ghis::shell::START_MARKER)
    );
}

#[test]
fn implicit_setup_uses_the_login_shell_environment_hint() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let home = temp.path().join("home");
    let config_home = temp.path().join("config");
    fs::create_dir_all(&home).expect("home directory");
    let drop_in = config_home.join("fish/conf.d/ghis.fish");

    let mut setup = isolated_ghis_command();
    setup
        .args(["shell", "setup", "--yes"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("SHELL", "/usr/bin/fish")
        .env_remove("ZDOTDIR")
        .env_remove("PSModulePath");
    setup
        .assert()
        .success()
        .stdout(predicate::str::contains("fish 集成"));
    assert!(drop_in.is_file());
    assert!(!home.join(".zshrc").exists());
}

#[test]
fn zsh_environment_hint_beats_a_bash_login_shell_for_implicit_print() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let home = temp.path().join("home");
    let zdotdir = temp.path().join("zsh");
    fs::create_dir_all(&home).expect("home directory");
    fs::create_dir_all(&zdotdir).expect("zsh directory");

    let mut command = isolated_ghis_command();
    command
        .args(["shell", "setup", "--print"])
        .env("HOME", &home)
        .env("ZDOTDIR", &zdotdir)
        .env("SHELL", "/bin/bash")
        .env("XDG_CONFIG_HOME", temp.path().join("config"));
    command
        .assert()
        .success()
        .stdout(predicate::str::contains("ghis_dispatch()"));
}

#[test]
fn git_wrapper_resolves_bound_profile_after_value_option_and_repeated_c() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let outer = temp.path().join("outer");
    let repository = outer.join("repo");
    fs::create_dir_all(&outer).expect("outer directory");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .expect("git init")
            .success()
    );
    assert!(
        Command::new("git")
            .args(["config", "--local", "ghis.profile", "work"])
            .current_dir(&repository)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("bind profile marker")
            .success()
    );

    let config_directory = temp.path().join("config/ghis");
    fs::create_dir_all(&config_directory).expect("config directory");
    fs::write(
        config_directory.join("config.toml"),
        r#"version = 1

[profiles.work]
host = "github.com"
login = "worker"
git_name = "Work Identity"
git_email = "work@example.test"
"#,
    )
    .expect("config");

    let init_output = isolated_ghis_command()
        .args(["shell", "init", "zsh"])
        .output()
        .expect("generate init");
    assert!(init_output.status.success());
    let init = temp.path().join("init.zsh");
    fs::write(&init, init_output.stdout).expect("init script");

    let binary = assert_cmd::cargo::cargo_bin!("ghis");
    let mut command = Command::new("zsh");
    command
        .args([
            "-f",
            "-c",
            "source \"$GHIS_TEST_INIT\"; git -c color.ui=false -C outer -C repo config user.name",
        ])
        .current_dir(temp.path())
        .env("GHIS_TEST_INIT", &init)
        .env(
            "PATH",
            prepend_path(binary.parent().expect("binary directory")),
        )
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    clear_ghis_environment(&mut command);
    let output = command.output().expect("run wrapped git");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "Work Identity\n");
}

#[test]
fn deleted_repository_binding_never_falls_back_to_default_profile() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let repository = temp.path().join("repo");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .expect("git init")
            .success()
    );
    assert!(
        Command::new("git")
            .args(["config", "--local", "ghis.profile", "deleted"])
            .current_dir(&repository)
            .status()
            .expect("stale binding")
            .success()
    );
    write_default_profile(&temp);

    let mut command = isolated_ghis_command();
    command
        .current_dir(&repository)
        .args(["git", "--", "var", "GIT_AUTHOR_IDENT"]);
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command
        .assert()
        .failure()
        .stdout(predicate::str::contains("Alice").not())
        .stderr(predicate::str::contains("仓库绑定的 Profile 已不存在"));
}

#[test]
fn stale_binding_credential_helper_stops_fallback_chain() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let repository = temp.path().join("repo");
    let bin = temp.path().join("bin");
    let trace = temp.path().join("gh-trace");
    fs::create_dir_all(&bin).expect("bin directory");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_GH_TRACE"
printf 'must-not-be-returned\n'
"#,
    );
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .expect("git init")
            .success()
    );
    assert!(
        Command::new("git")
            .args(["config", "--local", "ghis.profile", "deleted"])
            .current_dir(&repository)
            .status()
            .expect("stale binding")
            .success()
    );
    write_default_profile(&temp);

    let mut command = isolated_ghis_command();
    command
        .current_dir(&repository)
        .args(["credential-helper", "get"])
        .write_stdin("protocol=https\nhost=github.com\n\n")
        .env("PATH", prepend_path(&bin))
        .env("FAKE_GH_TRACE", &trace);
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command
        .assert()
        .failure()
        .stdout("quit=true\n\n")
        .stderr(predicate::str::contains("仓库绑定的 Profile 已不存在"))
        .stderr(predicate::str::contains("Alice").not())
        .stderr(predicate::str::contains("must-not-be-returned").not());
    assert!(!trace.exists(), "失效绑定不应尝试从 gh 读取 token");
}

#[test]
fn custom_config_is_pinned_for_native_git_credentials_and_named_hooks() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let repository = temp.path().join("repo");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .expect("git init")
            .success()
    );
    assert!(
        Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://github.com/worker/example.git",
            ])
            .current_dir(&repository)
            .status()
            .expect("git remote")
            .success()
    );

    // Keep a valid but different default config around. If a generated
    // command drops --config, the repository's `work` binding will be invalid.
    write_default_profile(&temp);
    let custom_config_relative = PathBuf::from("custom config's directory").join("identities.toml");
    let custom_config = temp.path().join(&custom_config_relative);
    fs::create_dir_all(custom_config.parent().expect("custom config parent"))
        .expect("custom config directory");
    fs::write(
        &custom_config,
        r#"version = 1

[profiles.work]
host = "github.com"
login = "worker"
git_name = "Work Identity"
git_email = "work@example.test"
"#,
    )
    .expect("custom config");

    let mut use_command = isolated_ghis_command();
    use_command
        .current_dir(temp.path())
        .arg("--config")
        .arg(&custom_config_relative)
        .args(["use", "work", "--repo"])
        .arg(&repository)
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for (key, value) in xdg_environment(&temp) {
        use_command.env(key, value);
    }
    use_command
        .assert()
        .success()
        .stdout(predicate::str::contains("已绑定 Profile `work`。"))
        .stdout(predicate::str::contains("Work Identity").not())
        .stdout(predicate::str::contains("Alice").not());

    let fake_bin = temp.path().join("bin");
    let trace = temp.path().join("gh-trace");
    fs::create_dir_all(&fake_bin).expect("bin directory");
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_GH_TRACE"
if [ "$*" = "auth token --hostname github.com --user worker" ]; then
  printf 'custom-config-token\n'
  exit 0
fi
printf 'unexpected account lookup: %s\n' "$*" >&2
exit 42
"#,
    );

    let mut credential = isolated_git_command();
    credential
        .current_dir(&repository)
        .args(["credential", "fill"])
        .write_stdin("protocol=https\nhost=github.com\n\n")
        .env("PATH", prepend_path(&fake_bin))
        .env("FAKE_GH_TRACE", &trace)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0");
    for (key, value) in xdg_environment(&temp) {
        credential.env(key, value);
    }
    credential
        .assert()
        .success()
        .stdout(predicate::str::contains("username=worker"))
        .stdout(predicate::str::contains("password=custom-config-token"))
        .stdout(predicate::str::contains("alice").not());

    let trace = fs::read_to_string(&trace).expect("gh trace");
    assert_eq!(trace, "auth token --hostname github.com --user worker\n");

    if ghis::git::supports_named_hooks() {
        let mut hook = isolated_git_command();
        hook.current_dir(&repository)
            .args(["hook", "run", "pre-push"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        for (key, value) in xdg_environment(&temp) {
            hook.env(key, value);
        }
        hook.assert()
            .success()
            .stderr(predicate::str::contains("GHIS Profile: work").not())
            .stderr(predicate::str::contains("Work Identity").not())
            .stderr(predicate::str::contains("Alice").not());
    }
}

#[test]
fn invalid_custom_config_stops_credentials_without_default_fallback() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let repository = temp.path().join("repo");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .expect("git init")
            .success()
    );
    write_default_profile(&temp);

    let invalid_config = temp.path().join("broken-custom.toml");
    fs::write(&invalid_config, "this is not valid = [toml\n").expect("invalid config");

    let fake_bin = temp.path().join("bin");
    let trace = temp.path().join("gh-trace");
    fs::create_dir_all(&fake_bin).expect("bin directory");
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_GH_TRACE"
printf 'fallback-secret\n'
"#,
    );

    let mut command = isolated_ghis_command();
    command
        .current_dir(&repository)
        .arg("--config")
        .arg(&invalid_config)
        .args(["credential-helper", "get"])
        .write_stdin("protocol=https\nhost=github.com\n\n")
        .env("PATH", prepend_path(&fake_bin))
        .env("FAKE_GH_TRACE", &trace);
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command
        .assert()
        .failure()
        .stdout("quit=true\n\n")
        .stderr(predicate::str::contains("配置错误"))
        .stderr(predicate::str::contains("Alice").not())
        .stderr(predicate::str::contains("fallback-secret").not());
    assert!(!trace.exists(), "配置解析失败不应尝试从 gh 读取 token");
}

#[test]
fn git_wrapper_uses_explicit_git_dir_and_work_tree_for_profile_resolution() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let outer = temp.path().join("outer");
    let repository = outer.join("repo");
    fs::create_dir_all(&outer).expect("outer directory");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .expect("git init")
            .success()
    );

    let config_directory = temp.path().join("config/ghis");
    fs::create_dir_all(&config_directory).expect("config directory");
    fs::write(
        config_directory.join("config.toml"),
        r#"version = 1

[behavior]
default_profile = "personal"

[profiles.personal]
host = "github.com"
login = "personal"
git_name = "Personal Identity"
git_email = "personal@example.test"

[profiles.work]
host = "github.com"
login = "worker"
git_name = "Work Identity"
git_email = "work@example.test"
"#,
    )
    .expect("config");

    let mut bind = isolated_ghis_command();
    bind.current_dir(temp.path())
        .args(["use", "work", "--repo", "outer/repo"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for (key, value) in xdg_environment(&temp) {
        bind.env(key, value);
    }
    bind.assert().success();

    let mut equals_form = isolated_ghis_command();
    equals_form
        .current_dir(temp.path())
        .args([
            "git",
            "--",
            "-C",
            "outer",
            "--git-dir=repo/.git",
            "--work-tree",
            "repo",
            "config",
            "--includes",
            "--get",
            "user.email",
        ])
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for (key, value) in xdg_environment(&temp) {
        equals_form.env(key, value);
    }
    equals_form.assert().success().stdout("work@example.test\n");

    let mut separated_form = isolated_ghis_command();
    separated_form
        .current_dir(temp.path())
        .args([
            "git",
            "--",
            "-C",
            "outer",
            "--git-dir",
            "repo/.git",
            "--work-tree=repo",
            "config",
            "--includes",
            "--get",
            "user.name",
        ])
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for (key, value) in xdg_environment(&temp) {
        separated_form.env(key, value);
    }
    separated_form.assert().success().stdout("Work Identity\n");
}

#[test]
fn git_aliases_receive_sensitive_banners_and_preflight_checks() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let repository = temp.path().join("repo");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .expect("git init")
            .success()
    );
    for (key, value) in [
        ("alias.ci", "commit"),
        (
            "alias.as-other",
            "commit --author='Alias Author <alias@example.test>'",
        ),
        ("alias.publish", "!git push"),
        ("remote.origin.url", "git@github.com:worker/example.git"),
    ] {
        assert!(
            Command::new("git")
                .args(["config", "--local", key, value])
                .current_dir(&repository)
                .status()
                .expect("git config")
                .success()
        );
    }
    let config_directory = temp.path().join("config/ghis");
    fs::create_dir_all(&config_directory).expect("config directory");
    fs::write(
        config_directory.join("config.toml"),
        r#"version = 1

[behavior]
default_profile = "work"
ssh_unmanaged = "fail"

[profiles.work]
host = "github.com"
login = "worker"
git_name = "Work Identity"
git_email = "work@example.test"
"#,
    )
    .expect("config");

    let mut commit = isolated_ghis_command();
    commit
        .current_dir(&repository)
        .args(["git", "--", "ci", "--allow-empty", "-m", "alias commit"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for (key, value) in xdg_environment(&temp) {
        commit.env(key, value);
    }
    commit
        .assert()
        .success()
        .stderr(predicate::str::contains("GHIS Profile: work").not())
        .stderr(predicate::str::contains("Work Identity").not())
        .stderr(predicate::str::contains("work@example.test").not());

    let mut alias_author = isolated_ghis_command();
    alias_author
        .current_dir(&repository)
        .args([
            "git",
            "--",
            "as-other",
            "--allow-empty",
            "-m",
            "alias author",
        ])
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for (key, value) in xdg_environment(&temp) {
        alias_author.env(key, value);
    }
    alias_author
        .assert()
        .success()
        .stderr(predicate::str::contains("commit --author"))
        .stderr(predicate::str::contains(
            "作者=Alias Author <alias@example.test>",
        ));

    let mut reuse_author = isolated_ghis_command();
    reuse_author
        .current_dir(&repository)
        .args(["git", "--", "commit", "--allow-empty", "-C", "HEAD"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for (key, value) in xdg_environment(&temp) {
        reuse_author.env(key, value);
    }
    reuse_author
        .assert()
        .success()
        .stderr(predicate::str::contains("commit -C"))
        .stderr(predicate::str::contains(
            "由被复用的提交决定（无法预先解析）",
        ));

    let author = Command::new("git")
        .args(["log", "-1", "--format=%an|%ae"])
        .current_dir(&repository)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("read reused author");
    assert!(author.status.success());
    assert_eq!(
        String::from_utf8_lossy(&author.stdout).trim(),
        "Alias Author|alias@example.test"
    );

    let mut push = isolated_ghis_command();
    push.current_dir(&repository)
        .args(["git", "--", "publish"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for (key, value) in xdg_environment(&temp) {
        push.env(key, value);
    }
    push.assert()
        .failure()
        .stderr(predicate::str::contains("当前 Profile 未纳管 SSH key"));
}

#[test]
fn commit_identity_overrides_are_reported_without_blocking() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let repository = temp.path().join("repo");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .expect("git init")
            .success()
    );
    let config_directory = temp.path().join("config/ghis");
    fs::create_dir_all(&config_directory).expect("config directory");
    fs::write(
        config_directory.join("config.toml"),
        r#"version = 1

[behavior]
default_profile = "work"

[profiles.work]
host = "github.com"
login = "worker"
git_name = "Work Identity"
git_email = "work@example.test"
"#,
    )
    .expect("config");

    let mut commit = isolated_ghis_command();
    commit
        .current_dir(&repository)
        .args([
            "git",
            "--",
            "-c",
            "user.name=Command Identity",
            "-c",
            "user.email=command@example.test",
            "-c",
            "author.email=config-author@example.test",
            "commit",
            "--author",
            "Flag Author <flag@example.test>",
            "--allow-empty",
            "-m",
            "identity override",
        ])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Environment Author")
        .env("GIT_AUTHOR_EMAIL", "author@example.test")
        .env("GIT_COMMITTER_NAME", "Environment Committer")
        .env("GIT_COMMITTER_EMAIL", "committer@example.test");
    for (key, value) in xdg_environment(&temp) {
        commit.env(key, value);
    }
    commit
        .assert()
        .success()
        .stderr(predicate::str::contains("GHIS Profile:").not())
        .stderr(predicate::str::contains(
            "配置身份=Work Identity <work@example.test>",
        ))
        .stderr(predicate::str::contains(
            "作者=Flag Author <flag@example.test>",
        ))
        .stderr(predicate::str::contains(
            "提交者=Environment Committer <committer@example.test>",
        ))
        .stderr(predicate::str::contains("git -c author.email"))
        // The fragment now sets `author.*`/`committer.*`, so a plain
        // `user.*` override no longer changes the identity of the commit.
        .stderr(predicate::str::contains("git -c user.name").not())
        .stderr(predicate::str::contains("环境变量 GIT_AUTHOR_NAME"))
        .stderr(predicate::str::contains("commit --author"))
        .stderr(predicate::str::contains("实际身份可能与配置身份不同"));

    let identity = Command::new("git")
        .args(["log", "-1", "--format=%an|%ae|%cn|%ce"])
        .current_dir(&repository)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("read commit identity");
    assert!(identity.status.success());
    assert_eq!(
        String::from_utf8_lossy(&identity.stdout).trim(),
        "Flag Author|flag@example.test|Environment Committer|committer@example.test"
    );
}

#[test]
fn direct_hook_banner_reports_git_resolved_author_and_committer() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let repository = temp.path().join("repository");
    fs::create_dir_all(&repository).expect("repository directory");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repository)
            .status()
            .expect("git init")
            .success()
    );

    let mut bind = isolated_ghis_command();
    bind.args([
        "use",
        "personal",
        "--repo",
        repository.to_str().expect("UTF-8 repository path"),
    ])
    .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for (key, value) in xdg_environment(&temp) {
        bind.env(key, value);
    }
    bind.assert().success();

    let mut hook = isolated_ghis_command();
    hook.current_dir(&repository)
        .args(["hook", "--hook", "prepare-commit-msg"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Actual Author")
        .env("GIT_AUTHOR_EMAIL", "actual-author@example.test")
        .env("GIT_COMMITTER_NAME", "Actual Committer")
        .env("GIT_COMMITTER_EMAIL", "actual-committer@example.test");
    for (key, value) in xdg_environment(&temp) {
        hook.env(key, value);
    }
    hook.assert()
        .success()
        .stderr(predicate::str::contains("GHIS Profile:").not())
        .stderr(predicate::str::contains("ghis: 警告："))
        .stderr(predicate::str::contains(
            "实际作者=Actual Author <actual-author@example.test>",
        ))
        .stderr(predicate::str::contains(
            "实际提交者=Actual Committer <actual-committer@example.test>",
        ));
}

#[test]
fn profile_description_can_be_added_and_cleared() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let configure = |command: &mut AssertCommand| {
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
    };

    let mut add = isolated_ghis_command();
    add.args([
        "profile",
        "add",
        "work",
        "--login",
        "worker",
        "--name",
        "Work Identity",
        "--email",
        "work@example.test",
        "--description",
        "公司项目",
    ]);
    configure(&mut add);
    add.assert().success();

    let mut list = isolated_ghis_command();
    list.args(["profile", "list"]);
    configure(&mut list);
    list.assert().success().stdout("work\n  公司项目\n");

    let mut show = isolated_ghis_command();
    show.args(["profile", "show", "work"]);
    configure(&mut show);
    show.assert()
        .success()
        .stdout(predicate::str::contains("描述：公司项目"));

    let mut clear = isolated_ghis_command();
    clear.args(["profile", "edit", "work", "--clear-description"]);
    configure(&mut clear);
    clear.assert().success();

    let mut list_after_clear = isolated_ghis_command();
    list_after_clear.args(["profile", "list"]);
    configure(&mut list_after_clear);
    list_after_clear.assert().success().stdout("work\n");
}

#[test]
fn profile_edit_preserves_unmentioned_one_password_and_signing_fields() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let config_directory = temp.path().join("config/ghis");
    fs::create_dir_all(&config_directory).expect("config directory");
    let config_file = config_directory.join("config.toml");
    fs::write(
        &config_file,
        r#"version = 1

[profiles.work]
host = "github.com"
login = "worker"
git_name = "Work Identity"
git_email = "old@example.test"

[profiles.work.ssh]
mode = "one-password"
public_key = "/keys/work.pub"
fingerprint = "SHA256:work"
agent_socket = "/run/user/1000/op-agent.sock"
proxy_jump = ["deploy@bastion.example:2222", "inner.example"]
forward_agent = true

[profiles.work.signing]
enabled = true
signing_key = "ssh-ed25519 AAAATEST"
program = "/opt/1Password/op-ssh-sign"
"#,
    )
    .expect("config");

    let mut edit = isolated_ghis_command();
    edit.args(["profile", "edit", "work", "--email", "new@example.test"]);
    for (key, value) in xdg_environment(&temp) {
        edit.env(key, value);
    }
    edit.assert().success();

    let config = Config::load(&config_file).expect("load edited config");
    let profile = config.profiles.get("work").expect("work profile");
    assert_eq!(profile.host, "github.com");
    assert_eq!(profile.login, "worker");
    assert_eq!(profile.git_name, "Work Identity");
    assert_eq!(profile.git_email, "new@example.test");
    let ssh = profile.ssh.as_ref().expect("SSH profile");
    assert_eq!(ssh.mode, SshMode::OnePassword);
    assert_eq!(ssh.public_key.as_deref(), Some(Path::new("/keys/work.pub")));
    assert_eq!(ssh.fingerprint.as_deref(), Some("SHA256:work"));
    assert_eq!(
        ssh.agent_socket.as_deref(),
        Some(Path::new("/run/user/1000/op-agent.sock"))
    );
    assert_eq!(
        ssh.proxy_jump,
        ["deploy@bastion.example:2222", "inner.example"]
    );
    assert!(ssh.forward_agent);
    assert!(profile.signing.enabled);
    assert_eq!(
        profile.signing.signing_key.as_deref(),
        Some("ssh-ed25519 AAAATEST")
    );
    assert_eq!(
        profile.signing.program.as_deref(),
        Some(Path::new("/opt/1Password/op-ssh-sign"))
    );
}

#[test]
fn profile_cli_configures_and_clears_managed_proxy_jump() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let config_file = temp.path().join("config/ghis/config.toml");

    let mut add = isolated_ghis_command();
    add.args([
        "profile",
        "add",
        "work",
        "--login",
        "worker",
        "--name",
        "Work Identity",
        "--email",
        "work@example.test",
        "--ssh",
        "managed",
        "--public-key",
        "/keys/work.pub",
        "--proxy-jump",
        "deploy@bastion.example:2222,inner.example",
        "--forward-agent",
    ]);
    for (key, value) in xdg_environment(&temp) {
        add.env(key, value);
    }
    add.assert().success();

    let config = Config::load(&config_file).expect("load managed proxy config");
    let ssh = config.profiles["work"].ssh.as_ref().expect("SSH profile");
    assert_eq!(
        ssh.proxy_jump,
        ["deploy@bastion.example:2222", "inner.example"]
    );
    assert!(ssh.forward_agent);

    let mut clear = isolated_ghis_command();
    clear.args([
        "profile",
        "edit",
        "work",
        "--clear-proxy-jump",
        "--forward-agent=false",
    ]);
    for (key, value) in xdg_environment(&temp) {
        clear.env(key, value);
    }
    clear.assert().success();

    let config = Config::load(&config_file).expect("load cleared proxy config");
    let ssh = config.profiles["work"].ssh.as_ref().expect("SSH profile");
    assert!(ssh.proxy_jump.is_empty());
    assert!(!ssh.forward_agent);
}

#[test]
fn profile_add_noreply_uses_canonical_github_login_without_email_scope() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let bin = temp.path().join("bin");
    let trace = temp.path().join("gh.trace");
    fs::create_dir_all(&bin).expect("bin directory");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_GH_TRACE"
case "$*" in
  "auth token --hostname github.com --user input-login") printf 'selected-token\n' ;;
  "api user")
    [ "$GH_TOKEN" = selected-token ] || exit 81
    [ "$GH_HOST" = github.com ] || exit 82
    printf '%s\n' '{"id":12345678,"login":"Xe0rF"}'
    ;;
  *) exit 83 ;;
esac
"#,
    );

    let mut add = isolated_ghis_command();
    add.args([
        "profile",
        "add",
        "personal",
        "--login",
        "input-login",
        "--name",
        "Xe0rF",
        "--github-noreply",
    ])
    .env("PATH", prepend_path(&bin))
    .env("FAKE_GH_TRACE", &trace);
    for (key, value) in xdg_environment(&temp) {
        add.env(key, value);
    }
    add.assert().success();

    let config = Config::load(temp.path().join("config/ghis/config.toml")).expect("config");
    assert_eq!(
        config.profiles["personal"].git_email,
        "12345678+Xe0rF@users.noreply.github.com"
    );
    let trace = fs::read_to_string(trace).expect("gh trace");
    assert!(trace.contains("api user\n"));
    assert!(!trace.contains("user/emails"));
    assert!(!trace.contains("selected-token"));
}

#[test]
fn profile_mail_lists_noreply_when_email_endpoint_has_no_scope() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
case "$*" in
  "auth token --hostname github.com --user alice") printf 'selected-token\n' ;;
  "api user") printf '%s\n' '{"id":42,"login":"CanonicalLogin"}' ;;
  "api user/emails")
    printf 'requires user:email scope; token=selected-token' >&2
    exit 1
    ;;
  *) exit 84 ;;
esac
"#,
    );

    let mut mail = isolated_ghis_command();
    mail.args(["profile", "mail", "personal", "--json"])
        .env("PATH", prepend_path(&bin));
    for (key, value) in xdg_environment(&temp) {
        mail.env(key, value);
    }
    let output = mail.output().expect("run profile mail");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let candidates: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(candidates.as_array().unwrap().len(), 1);
    assert_eq!(
        candidates[0]["email"],
        "42+CanonicalLogin@users.noreply.github.com"
    );
    assert_eq!(candidates[0]["noreply"], true);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!combined.contains("selected-token"));
}

#[test]
fn profile_mail_text_labels_the_account_and_indents_candidates() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).expect("bin directory");
    write_executable(
        &bin.join("gh"),
        r#"#!/bin/sh
case "$*" in
  "auth token --hostname github.com --user alice") printf 'selected-token\n' ;;
  "api user") printf '%s\n' '{"id":42,"login":"CanonicalLogin"}' ;;
  "api user/emails") printf '%s\n' '[]' ;;
  *) exit 84 ;;
esac
"#,
    );

    let mut mail = isolated_ghis_command();
    mail.args(["profile", "mail", "personal"])
        .env("PATH", prepend_path(&bin));
    for (key, value) in xdg_environment(&temp) {
        mail.env(key, value);
    }
    mail.assert().success().stdout(
        "github.com/alice 的提交邮箱候选：\n  42+CanonicalLogin@users.noreply.github.com（GitHub noreply，已验证）\n",
    );
}

#[test]
fn profile_noreply_rejects_enterprise_hosts_without_contacting_gh() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let bin = temp.path().join("bin");
    let trace = temp.path().join("gh.trace");
    fs::create_dir_all(&bin).expect("bin directory");
    write_executable(
        &bin.join("gh"),
        "#!/bin/sh\nprintf 'unexpected\\n' > \"$FAKE_GH_TRACE\"\nexit 85\n",
    );

    let mut add = isolated_ghis_command();
    add.args([
        "profile",
        "add",
        "enterprise",
        "--host",
        "git.example.test",
        "--login",
        "alice",
        "--name",
        "Alice",
        "-N",
    ])
    .env("PATH", prepend_path(&bin))
    .env("FAKE_GH_TRACE", &trace);
    for (key, value) in xdg_environment(&temp) {
        add.env(key, value);
    }
    add.assert()
        .failure()
        .stderr(predicate::str::contains("只支持 github.com"));
    assert!(!trace.exists());
}

#[test]
fn config_commands_list_and_update_behavior_with_short_keys() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);

    let mut list = isolated_ghis_command();
    list.args(["config", "list", "--json"]);
    for (key, value) in xdg_environment(&temp) {
        list.env(key, value);
    }
    let output = list.output().expect("list behavior settings");
    assert!(output.status.success());
    let settings: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(settings.as_array().unwrap().len(), 8);
    assert!(
        settings
            .as_array()
            .unwrap()
            .iter()
            .any(|setting| { setting[0] == "credential_routing" && setting[1] == "per-host" })
    );

    let mut set = isolated_ghis_command();
    set.args(["config", "set", "display-identity", "never"]);
    for (key, value) in xdg_environment(&temp) {
        set.env(key, value);
    }
    set.assert()
        .success()
        .stdout(predicate::str::contains("behavior.display_identity=never"));

    let mut get = isolated_ghis_command();
    get.args(["config", "get", "behavior.display-identity"]);
    for (key, value) in xdg_environment(&temp) {
        get.env(key, value);
    }
    get.assert().success().stdout("never\n");

    let mut unknown = isolated_ghis_command();
    unknown.args(["config", "get", "missing"]);
    for (key, value) in xdg_environment(&temp) {
        unknown.env(key, value);
    }
    unknown
        .assert()
        .failure()
        .stderr(predicate::str::contains("可用值"));
}

#[test]
fn discover_and_doctor_refresh_the_same_redacted_account_cache() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let fake_bin = temp.path().join("bin");
    fs::create_dir_all(&fake_bin).expect("fake bin directory");
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
if [ "$1" = auth ] && [ "$2" = status ]; then
  printf '{"hosts":{"git.example.com":[{"host":"git.example.com","login":"%s","active":true,"state":"success","tokenSource":"keyring"}]}}\n' "$FAKE_GH_LOGIN"
  exit 0
fi
printf 'gh version test\n'
"#,
    );

    let mut discover = isolated_ghis_command();
    discover
        .args(["discover", "--json"])
        .env("PATH", prepend_path(&fake_bin))
        .env("FAKE_GH_LOGIN", "alice");
    for (key, value) in xdg_environment(&temp) {
        discover.env(key, value);
    }
    discover.assert().success();

    let cache = temp.path().join("cache/ghis/accounts.json");
    let first = ghis::github::load_discovery_cache(&cache)
        .expect("read discovery cache")
        .expect("discovery cache exists");
    assert_eq!(first.accounts[0].login, "alice");
    assert_eq!(
        fs::metadata(&cache).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let mut doctor = isolated_ghis_command();
    doctor
        .args(["doctor", "--json"])
        .env("PATH", prepend_path(&fake_bin))
        .env("FAKE_GH_LOGIN", "bob");
    for (key, value) in xdg_environment(&temp) {
        doctor.env(key, value);
    }
    doctor.assert().success();

    let second = ghis::github::load_discovery_cache(&cache)
        .expect("read refreshed discovery cache")
        .expect("refreshed discovery cache exists");
    assert_eq!(second.accounts[0].login, "bob");
    assert_eq!(second.accounts[0].host, "git.example.com");
}

#[test]
fn discover_keeps_state_failure_accounts_as_offline_cache_entries() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let fake_bin = temp.path().join("bin");
    fs::create_dir_all(&fake_bin).expect("fake bin directory");
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
printf '{"hosts":{"github.com":[{"login":"alice","state":"failure","error":"offline"}]}}\n'
exit 1
"#,
    );

    let mut command = isolated_ghis_command();
    command
        .args(["discover", "--json"])
        .env("PATH", prepend_path(&fake_bin));
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command
        .assert()
        .success()
        .stdout(predicate::str::contains("\"command_succeeded\": false"))
        .stdout(predicate::str::contains("\"offline\": true"));

    let cache = temp.path().join("cache/ghis/accounts.json");
    let cached = ghis::github::load_discovery_cache(&cache)
        .expect("read discovery cache")
        .expect("discovery cache exists");
    assert!(cached.offline);
    assert!(!cached.accounts[0].verified);
    assert_eq!(cached.accounts[0].state.as_deref(), Some("failure"));
}

#[test]
fn profile_mutation_never_writes_an_inherited_ghis_config_path() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let outside_config = temp.path().join("sentinel/real-config.toml");
    fs::create_dir_all(outside_config.parent().expect("sentinel parent"))
        .expect("sentinel directory");
    let sentinel = r#"version = 1

[profiles.sentinel]
host = "github.com"
login = "sentinel"
git_name = "Sentinel"
git_email = "sentinel@example.test"
"#;
    fs::write(&outside_config, sentinel).expect("sentinel config");

    let mut command = AssertCommand::cargo_bin("ghis").expect("ghis binary");
    command
        .args([
            "profile",
            "add",
            "isolated",
            "--login",
            "isolated-user",
            "--name",
            "Isolated User",
            "--email",
            "isolated@example.test",
        ])
        .env("GHIS_CONFIG", &outside_config)
        .env("GHIS_PROFILE", "sentinel");
    clear_ghis_assert_environment(&mut command);
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command.assert().success();

    assert_eq!(
        fs::read_to_string(&outside_config).expect("sentinel remains"),
        sentinel
    );
    assert!(
        !outside_config.with_extension("toml.lock").exists(),
        "an inherited config path must not even receive a lock file"
    );
    let isolated_config = temp.path().join("config/ghis/config.toml");
    let config = Config::load(&isolated_config).expect("isolated config");
    assert!(config.profiles.contains_key("isolated"));
}

fn write_absent_custom_config(temp: &TempDir) -> PathBuf {
    temp.path().join("absent-identities").join("config.toml")
}

#[test]
fn missing_explicit_config_fails_read_commands_without_default_or_gh_fallback() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let repository = temp.path().join("repo");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .expect("git init")
            .success()
    );
    // A complete default configuration exists. Every command below points at
    // a different, absent file and must fail instead of reading this one.
    write_default_profile(&temp);

    let absent = write_absent_custom_config(&temp);
    let configure = |command: &mut AssertCommand| {
        command
            .current_dir(&repository)
            .arg("--config")
            .arg(&absent);
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
    };

    let mut status = isolated_ghis_command();
    configure(&mut status);
    status.arg("status");
    status
        .assert()
        .failure()
        .stderr(predicate::str::contains("指定的配置文件不存在"))
        .stderr(predicate::str::contains(absent.display().to_string()))
        .stderr(predicate::str::contains("Alice").not());

    let mut context = isolated_ghis_command();
    configure(&mut context);
    context.arg("context");
    context
        .assert()
        .failure()
        .stderr(predicate::str::contains("指定的配置文件不存在"));

    // The credential helper must stop Git's helper chain quietly.
    let mut helper = isolated_ghis_command();
    configure(&mut helper);
    helper
        .args(["credential-helper", "get"])
        .write_stdin("protocol=https\nhost=github.com\n\n");
    helper
        .assert()
        .failure()
        .stdout("quit=true\n\n")
        .stderr(predicate::str::contains("指定的配置文件不存在"));

    // The git wrapper must not fall back to the default identity either.
    // A read-only `git config` probe is deliberately passed through untouched;
    // an identity-writing command goes through profile resolution and fails.
    let mut wrapper = isolated_ghis_command();
    configure(&mut wrapper);
    wrapper.args([
        "git",
        "--",
        "commit",
        "--allow-empty",
        "-m",
        "identity probe",
    ]);
    wrapper
        .assert()
        .failure()
        .stderr(predicate::str::contains("指定的配置文件不存在"))
        .stderr(predicate::str::contains("Alice").not());

    assert!(
        !temp.path().join("cache/ghis/accounts.json").exists(),
        "缺失显式配置时不得创建账号缓存"
    );

    // The custom-config namespace directories must not be created for a file
    // that does not exist.
    let namespace = temp
        .path()
        .join("cache/ghis")
        .read_dir()
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().starts_with("config-"))
        })
        .unwrap_or(false);
    assert!(!namespace, "缺失显式配置时不得创建自定义命名空间缓存目录");
}

#[test]
fn ghis_config_environment_variable_is_strict_for_missing_files() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let absent = write_absent_custom_config(&temp);

    let mut command = isolated_ghis_command();
    command
        .current_dir(temp.path())
        .env("GHIS_CONFIG", &absent)
        .arg("status");
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command
        .assert()
        .failure()
        .stderr(predicate::str::contains("指定的配置文件不存在"))
        .stderr(predicate::str::contains(absent.display().to_string()))
        .stderr(predicate::str::contains("Alice").not());
}

#[test]
fn writing_commands_can_bootstrap_a_missing_explicit_config() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let absent = write_absent_custom_config(&temp);
    let configure = |command: &mut AssertCommand| {
        command
            .current_dir(temp.path())
            .arg("--config")
            .arg(&absent);
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
    };

    let mut add_profile = isolated_ghis_command();
    configure(&mut add_profile);
    add_profile.args([
        "profile",
        "add",
        "work",
        "-l",
        "worker",
        "-n",
        "Work Identity",
        "-e",
        "work@example.test",
    ]);
    add_profile
        .assert()
        .success()
        .stdout(predicate::str::contains("已添加 profile `work`"));

    let mut add_rule = isolated_ghis_command();
    configure(&mut add_rule);
    add_rule.args([
        "rule",
        "add",
        "work-rule",
        "--profile",
        "work",
        "--owner",
        "acme",
    ]);
    add_rule
        .assert()
        .success()
        .stdout(predicate::str::contains("已添加规则 `work-rule`"));

    let mut set_config = isolated_ghis_command();
    configure(&mut set_config);
    set_config.args(["config", "set", "display-identity", "always"]);
    set_config
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "已设置 behavior.display_identity=always",
        ));

    // The bootstrapped file must live at the explicit path, and a follow-up
    // strict read now succeeds against it.
    let saved = Config::load(&absent).expect("bootstrapped config");
    assert!(saved.profiles.contains_key("work"));
    assert_eq!(saved.rules.len(), 1);
    assert_eq!(
        saved.behavior.display_identity,
        ghis::config::DisplayIdentity::Always
    );

    let mut status = isolated_ghis_command();
    configure(&mut status);
    status.arg("status");
    status.assert().success();

    // The default XDG config must stay untouched by the custom namespace.
    assert!(!temp.path().join("config/ghis/config.toml").exists());
}

#[test]
fn doctor_warns_about_unknown_keys_and_saving_keeps_them() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let directory = temp.path().join("config/ghis");
    fs::create_dir_all(&directory).expect("config directory");
    let config_file = directory.join("config.toml");
    fs::write(
        &config_file,
        r#"version = 1
future_root = "keep"

[behavior]
default_profile = "personal"
futur_behaviour = true

[profiles.personal]
host = "github.com"
login = "alice"
git_name = "Alice"
git_email = "alice@example.test"
discription = "typo"

[[rules]]
id = "keep"
profile = "personal"
prirority = 5
"#,
    )
    .expect("config with unknown keys");

    let run = |json: bool| {
        let mut command = isolated_ghis_command();
        command.current_dir(temp.path()).arg("doctor");
        if json {
            command.arg("--json");
        }
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.output().expect("run doctor")
    };

    let human = run(false);
    assert!(human.status.success());
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("未识别的键"), "{stdout}");
    assert!(stdout.contains("future_root"));
    assert!(stdout.contains("behavior.futur_behaviour"));
    assert!(stdout.contains("profiles.personal.discription"));
    assert!(stdout.contains("rules[0].prirority"));

    let report: serde_json::Value = serde_json::from_slice(&run(true).stdout).expect("doctor JSON");
    let findings = report["findings"]["findings"]
        .as_array()
        .expect("findings array");
    assert!(
        findings.iter().any(|finding| {
            finding["code"] == "config_unknown_key"
                && finding["value"]
                    .as_str()
                    .is_some_and(|text| text.contains("future_root"))
        }),
        "JSON findings must include unknown keys: {findings:?}"
    );

    // A profile edit must keep the unknown keys on disk.
    let mut edit = isolated_ghis_command();
    edit.current_dir(temp.path()).args([
        "profile",
        "edit",
        "personal",
        "--description",
        "正确拼写",
    ]);
    for (key, value) in xdg_environment(&temp) {
        edit.env(key, value);
    }
    edit.assert().success();

    let saved = fs::read_to_string(&config_file).expect("saved config");
    assert!(saved.contains("future_root = \"keep\""));
    assert!(saved.contains("futur_behaviour = true"));
    assert!(saved.contains("discription"), "未知键必须保留");
}

#[test]
fn explicit_config_error_paths_stay_actionable() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let configure = |command: &mut AssertCommand, config: &Path| {
        command.current_dir(temp.path()).arg("--config").arg(config);
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
    };

    // A directory instead of a file must surface an I/O error, not defaults.
    let directory_path = temp.path().join("config-as-directory");
    fs::create_dir_all(&directory_path).expect("directory");
    let mut command = isolated_ghis_command();
    configure(&mut command, &directory_path);
    command.arg("status");
    command
        .assert()
        .failure()
        .stderr(predicate::str::contains("ghis:"))
        .stderr(predicate::str::contains("Alice").not());

    // Broken TOML keeps its parse error.
    let broken = temp.path().join("broken.toml");
    fs::write(&broken, "this is not valid = [toml\n").expect("broken TOML");
    let mut command = isolated_ghis_command();
    configure(&mut command, &broken);
    command.arg("status");
    command
        .assert()
        .failure()
        .stderr(predicate::str::contains("配置错误"));

    // A future schema version must be rejected instead of guessed.
    let future = temp.path().join("future.toml");
    fs::write(&future, "version = 99\n").expect("future version");
    let mut command = isolated_ghis_command();
    configure(&mut command, &future);
    command.arg("status");
    command
        .assert()
        .failure()
        .stderr(predicate::str::contains("unsupported version"));

    // A rule that references a missing profile still fails validation.
    let dangling = temp.path().join("dangling-rule.toml");
    fs::write(
        &dangling,
        r#"version = 1

[[rules]]
id = "dangling"
profile = "missing"
"#,
    )
    .expect("dangling rule config");
    let mut command = isolated_ghis_command();
    configure(&mut command, &dangling);
    command.arg("status");
    command
        .assert()
        .failure()
        .stderr(predicate::str::contains("missing profile"));
}

#[test]
fn missing_default_config_keeps_first_run_behavior() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let mut command = isolated_ghis_command();
    command.current_dir(temp.path()).arg("status");
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command
        .assert()
        .success()
        .stdout(predicate::str::contains("当前 Profile：未解析"));

    let mut list = isolated_ghis_command();
    list.current_dir(temp.path()).args(["profile", "list"]);
    for (key, value) in xdg_environment(&temp) {
        list.env(key, value);
    }
    list.assert().success();

    // The first write bootstraps the default location without strict errors.
    let mut add = isolated_ghis_command();
    add.current_dir(temp.path()).args([
        "profile",
        "add",
        "personal",
        "-l",
        "alice",
        "-n",
        "Alice",
        "-e",
        "alice@example.test",
    ]);
    for (key, value) in xdg_environment(&temp) {
        add.env(key, value);
    }
    add.assert().success();
}

#[test]
fn unreadable_explicit_config_reports_an_io_error_instead_of_defaults() {
    if std::env::var("GHIS_TEST_AS_ROOT").is_ok() {
        return;
    }
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let secret = temp.path().join("secret.toml");
    fs::write(&secret, "version = 1\n").expect("secret config");
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).expect("lock down");

    let mut command = isolated_ghis_command();
    command
        .current_dir(temp.path())
        .arg("--config")
        .arg(&secret)
        .arg("status");
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command
        .assert()
        .failure()
        .stderr(predicate::str::contains("ghis:"))
        .stderr(predicate::str::contains("Alice").not());
}

#[test]
fn missing_explicit_config_credential_helper_never_contacts_gh() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_default_profile(&temp);
    let repository = temp.path().join("repo");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .expect("git init")
            .success()
    );

    let absent = write_absent_custom_config(&temp);
    let fake_bin = temp.path().join("bin");
    let trace = temp.path().join("gh-trace");
    fs::create_dir_all(&fake_bin).expect("bin directory");
    write_executable(
        &fake_bin.join("gh"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$GHIS_TEST_GH_TRACE"
printf 'fallback-secret\n'
"#,
    );

    let mut command = isolated_ghis_command();
    command
        .current_dir(&repository)
        .arg("--config")
        .arg(&absent)
        .args(["credential-helper", "get"])
        .write_stdin("protocol=https\nhost=github.com\n\n")
        .env("PATH", prepend_path(&fake_bin))
        .env("GHIS_TEST_GH_TRACE", &trace);
    for (key, value) in xdg_environment(&temp) {
        command.env(key, value);
    }
    command
        .assert()
        .failure()
        .stdout("quit=true\n\n")
        .stderr(predicate::str::contains("指定的配置文件不存在"))
        .stderr(predicate::str::contains("fallback-secret").not());
    assert!(
        !trace.exists(),
        "缺失显式配置时 credential helper 不得调用 gh"
    );
}

#[test]
fn credential_mode_flags_round_trip_through_the_config_file() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let config_directory = temp.path().join("config/ghis");
    fs::create_dir_all(&config_directory).expect("config directory");
    let config_file = config_directory.join("config.toml");
    fs::write(&config_file, "version = 1\n").expect("config");

    let mut add = isolated_ghis_command();
    add.args([
        "profile",
        "add",
        "gitlab",
        "--host",
        "git.example.test",
        "--login",
        "frez79",
        "--name",
        "frez79",
        "--email",
        "frez79@example.test",
        "--credential-mode",
        "none",
    ]);
    for (key, value) in xdg_environment(&temp) {
        add.env(key, value);
    }
    add.assert().success();

    let written = fs::read_to_string(&config_file).expect("read config");
    assert!(written.contains(r#"credential_mode = "none""#), "{written}");
    assert!(
        !written.contains("credential_command"),
        "none must not gain a command: {written}"
    );

    let mut edit = isolated_ghis_command();
    edit.args([
        "profile",
        "edit",
        "gitlab",
        "--credential-mode",
        "command",
        "--credential-command",
        "op,read,op://Private/GitLab/frez79/credential",
        "--credential-username",
        "oauth2",
    ]);
    for (key, value) in xdg_environment(&temp) {
        edit.env(key, value);
    }
    edit.assert().success();

    let written = fs::read_to_string(&config_file).expect("read config");
    assert!(
        written.contains(r#"credential_mode = "command""#),
        "{written}"
    );
    assert!(
        written.contains("op://Private/GitLab/frez79/credential"),
        "{written}"
    );
    assert!(
        written.contains(r#"credential_username = "oauth2""#),
        "{written}"
    );

    let mut show = isolated_ghis_command();
    show.args(["profile", "show", "gitlab"]);
    for (key, value) in xdg_environment(&temp) {
        show.env(key, value);
    }
    show.assert()
        .success()
        .stdout(predicate::str::contains("凭据模式：command"))
        .stdout(predicate::str::contains(
            "取件命令：op read op://Private/GitLab/frez79/credential",
        ));

    let mut clear = isolated_ghis_command();
    clear.args(["profile", "edit", "gitlab", "--clear-credential-command"]);
    for (key, value) in xdg_environment(&temp) {
        clear.env(key, value);
    }
    // The command is gone while the mode still says `command`, so validation
    // must refuse rather than save a profile that cannot resolve anything.
    clear.assert().failure();
    let written = fs::read_to_string(&config_file).expect("read config");
    assert!(
        written.contains(r#"credential_mode = "command""#),
        "a rejected edit must not partially apply: {written}"
    );
}

/// `ghis status` exists to answer "which identity will my commit carry".
/// Reading the identity without the Profile's fragment answered a different
/// question: an unbound repository reported `~/.gitconfig` while its commits
/// used the Profile.  Cover both sides so they cannot drift apart again.
#[test]
fn status_reports_the_identity_an_unbound_commit_would_carry() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let config_home = temp.path().join("config");
    let ghis_config = config_home.join("ghis/config.toml");
    fs::create_dir_all(ghis_config.parent().expect("config parent")).expect("config directory");
    fs::write(
        &ghis_config,
        r#"version = 1

[behavior]
default_profile = "flowecho"

[profiles.flowecho]
host = "git.example.test"
login = "worker"
git_name = "Flowecho Identity"
git_email = "35-worker@users.noreply.git.example.test"
credential_mode = "none"
"#,
    )
    .expect("ghis config");

    let repository = temp.path().join("repo");
    fs::create_dir_all(&repository).expect("repository");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repository)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "git@git.example.test:worker/repo.git"
            ])
            .current_dir(&repository)
            .status()
            .unwrap()
            .success()
    );
    // A global identity that disagrees with the Profile, so reading it would
    // be visible.
    let global = temp.path().join("global.gitconfig");
    fs::write(
        &global,
        "[user]\n\tname = Global Identity\n\temail = global@example.test\n",
    )
    .expect("global config");

    let run = |args: &[&str]| {
        let mut command = isolated_ghis_command();
        command
            .current_dir(&repository)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", &global)
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0");
        for (key, value) in xdg_environment(&temp) {
            command.env(key, value);
        }
        command.output().expect("run ghis")
    };

    let status = run(&["status", "--json"]);
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&status.stdout).expect("status JSON");
    assert_eq!(report["profile"], "flowecho");
    assert_eq!(report["author"]["name"], "Flowecho Identity");
    assert_eq!(
        report["author"]["email"],
        "35-worker@users.noreply.git.example.test"
    );

    // The commit identity ghis would use, read back through the wrapper.
    let ident = run(&["git", "--", "var", "GIT_AUTHOR_IDENT"]);
    assert!(
        ident.status.success(),
        "{}",
        String::from_utf8_lossy(&ident.stderr)
    );
    let ident = String::from_utf8_lossy(&ident.stdout);
    assert!(
        ident.contains("Flowecho Identity <35-worker@users.noreply.git.example.test>"),
        "status and the commit identity disagree: {ident}"
    );
}
