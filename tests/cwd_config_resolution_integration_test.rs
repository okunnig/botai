use assert_cmd::Command;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use predicates::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;

use botai::config::Config;
use botai::session::SessionRegistry;
use botai::tui::dashboard::DashboardState;
use botai::tui::TuiApp;

fn botai_cmd(cwd: &Path, home: &Path, xdg_config_home: &Path, appdata: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_botai"));
    cmd.current_dir(cwd)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", xdg_config_home)
        .env("APPDATA", appdata)
        .env("BOTAI_NO_UPDATE_CHECK", "1")
        .env_remove("BOTAI_REPOS_DIR");
    cmd
}

fn default_config_path(xdg_config_home: &Path, appdata: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let _ = xdg_config_home;
        appdata.join("botai").join("config.toml")
    }
    #[cfg(not(windows))]
    {
        let _ = appdata;
        xdg_config_home.join("botai").join("config.toml")
    }
}

fn init_git_repo(path: &Path) {
    fs::create_dir_all(path).expect("create mock repo dir");

    let init = std::process::Command::new("git")
        .args(["init", "-b", "main"])
        .current_dir(path)
        .status()
        .or_else(|_| {
            std::process::Command::new("git")
                .arg("init")
                .current_dir(path)
                .status()
        })
        .expect("git init failed");
    assert!(init.success(), "git init must succeed");

    let user_name = std::process::Command::new("git")
        .args(["config", "user.name", "Botai Test"])
        .current_dir(path)
        .status()
        .expect("git config user.name");
    assert!(user_name.success());

    let user_email = std::process::Command::new("git")
        .args(["config", "user.email", "test@botai.dev"])
        .current_dir(path)
        .status()
        .expect("git config user.email");
    assert!(user_email.success());

    fs::write(path.join("README.md"), "# Mock Repo\n").expect("write README.md");
    let add = std::process::Command::new("git")
        .args(["add", "README.md"])
        .current_dir(path)
        .status()
        .expect("git add failed");
    assert!(add.success(), "git add must succeed");

    let commit = std::process::Command::new("git")
        .args(["commit", "-m", "Initial commit"])
        .current_dir(path)
        .status()
        .expect("git commit failed");
    assert!(commit.success(), "git commit must succeed");
}

fn write_minimal_config(path: &Path, repos_dir: &Path, template_name: &str, repo_entries: &[&str]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create config parent directory");
    }
    let repos_literal = repo_entries
        .iter()
        .map(|entry| format!("\"{}\"", entry.replace('\\', "/")))
        .collect::<Vec<_>>()
        .join(", ");
    let content = format!(
        "default_agent = \"claude\"\nrepos_dir = \"{}\"\n\n[templates.{}]\nrepos = [{}]\n",
        repos_dir.display().to_string().replace('\\', "/"),
        template_name,
        repos_literal
    );
    fs::write(path, content).expect("write config file");
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn test_cli_dot_botai_config_toml_beats_dot_botai_toml_and_does_not_merge() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");
    let appdata = tmp.path().join("appdata");
    let repos_dir = tmp.path().join("repos");
    let cwd = home.join("workspace");
    fs::create_dir_all(&cwd).expect("create cwd");

    let global_cfg = default_config_path(&xdg, &appdata);
    write_minimal_config(&global_cfg, &repos_dir, "global-only", &[]);

    let dotfile_cfg = cwd.join(".botai.toml");
    write_minimal_config(&dotfile_cfg, &repos_dir, "dotfile-tpl", &[]);

    let dotdir_cfg = cwd.join(".botai").join("config.toml");
    write_minimal_config(&dotdir_cfg, &repos_dir, "dotdir-tpl", &[]);

    let out1 = botai_cmd(&cwd, &home, &xdg, &appdata)
        .arg("list")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout1 = String::from_utf8_lossy(&out1);
    assert!(stdout1.contains("Config File:"), "stdout: {stdout1}");
    assert!(
        stdout1.contains(".botai/config.toml")
            || stdout1.contains(".botai\\config.toml")
            || stdout1.contains(".botai\\\\config.toml"),
        "expected .botai/config.toml in stdout: {stdout1}"
    );
    assert!(stdout1.contains("dotdir-tpl"), "stdout: {stdout1}");
    assert!(
        !stdout1.contains("dotfile-tpl"),
        "must not merge .botai.toml: {stdout1}"
    );
    assert!(
        !stdout1.contains("global-only"),
        "must not merge global config: {stdout1}"
    );

    fs::remove_file(&dotdir_cfg).expect("remove .botai/config.toml");

    let out2 = botai_cmd(&cwd, &home, &xdg, &appdata)
        .arg("list")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout2 = String::from_utf8_lossy(&out2);
    assert!(stdout2.contains("Config File:"), "stdout: {stdout2}");
    assert!(stdout2.contains(".botai.toml"), "stdout: {stdout2}");
    assert!(stdout2.contains("dotfile-tpl"), "stdout: {stdout2}");
    assert!(!stdout2.contains("dotdir-tpl"), "stdout: {stdout2}");
    assert!(
        !stdout2.contains("global-only"),
        "must not merge global config: {stdout2}"
    );
}

#[test]
fn test_cli_upward_traversal_resolves_ancestor_without_merging() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");
    let appdata = tmp.path().join("appdata");
    let repos_dir = tmp.path().join("repos");
    let cwd = home.join("org").join("team").join("service");
    fs::create_dir_all(&cwd).expect("create nested cwd");

    let global_cfg = default_config_path(&xdg, &appdata);
    write_minimal_config(&global_cfg, &repos_dir, "global-tpl", &[]);

    let home_cfg = home.join(".botai.toml");
    write_minimal_config(&home_cfg, &repos_dir, "home-tpl", &[]);

    let org_cfg = home.join("org").join(".botai").join("config.toml");
    write_minimal_config(&org_cfg, &repos_dir, "org-tpl", &[]);

    let out = botai_cmd(&cwd, &home, &xdg, &appdata)
        .arg("list")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out);
    assert!(stdout.contains("Config File:"), "stdout: {stdout}");
    assert!(
        stdout.contains(".botai/config.toml")
            || stdout.contains(".botai\\config.toml")
            || stdout.contains(".botai\\\\config.toml"),
        "expected ancestor .botai/config.toml in stdout: {stdout}"
    );
    assert!(stdout.contains("org-tpl"), "stdout: {stdout}");
    assert!(
        !stdout.contains("home-tpl"),
        "must not merge $HOME/.botai.toml: {stdout}"
    );
    assert!(
        !stdout.contains("global-tpl"),
        "must not merge global config: {stdout}"
    );
}

/// Note: `directories::BaseDirs::new()` reads `HOME`/`XDG_CONFIG_HOME` on Linux/BSD,
/// while Windows/macOS use OS APIs (`SHGetKnownFolderPath` / `~/Library/Application Support`).
/// Cross-platform `$HOME` boundary & default fallback are also tested unconditionally via
/// `Config::resolve_path_with_home` in `src/config/mod.rs`.
#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn test_cli_traversal_stops_at_home_inclusive_and_falls_back_to_default() {
    let tmp = TempDir::new().expect("tempdir");
    let above_home = tmp.path().join("above_home");
    let home = above_home.join("home");
    let xdg = tmp.path().join("xdg");
    let appdata = tmp.path().join("appdata");
    let repos_dir = tmp.path().join("repos");
    let cwd = home.join("sub").join("app");
    fs::create_dir_all(&cwd).expect("create cwd");

    let above_cfg = above_home.join(".botai.toml");
    write_minimal_config(&above_cfg, &repos_dir, "above-home-tpl", &[]);

    let default_cfg = default_config_path(&xdg, &appdata);
    write_minimal_config(&default_cfg, &repos_dir, "default-tpl", &[]);

    let out_default = botai_cmd(&cwd, &home, &xdg, &appdata)
        .arg("list")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout_default = String::from_utf8_lossy(&out_default);
    assert!(
        stdout_default.contains("default-tpl"),
        "should fall back to default config: {stdout_default}"
    );
    assert!(
        !stdout_default.contains("above-home-tpl"),
        "must not traverse above $HOME: {stdout_default}"
    );

    let home_cfg = home.join(".botai.toml");
    write_minimal_config(&home_cfg, &repos_dir, "home-tpl", &[]);

    let out_home = botai_cmd(&cwd, &home, &xdg, &appdata)
        .arg("list")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout_home = String::from_utf8_lossy(&out_home);
    assert!(
        stdout_home.contains("home-tpl"),
        "must inclusively resolve $HOME/.botai.toml: {stdout_home}"
    );
    assert!(
        !stdout_home.contains("default-tpl"),
        "must not merge default config: {stdout_home}"
    );
    assert!(
        !stdout_home.contains("above-home-tpl"),
        "must not traverse above $HOME: {stdout_home}"
    );
}

#[test]
fn test_cli_explicit_config_flag_bypasses_cwd_traversal() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");
    let appdata = tmp.path().join("appdata");
    let repos_dir = tmp.path().join("repos");
    let cwd = home.join("project");
    fs::create_dir_all(&cwd).expect("create cwd");

    let cwd_cfg = cwd.join(".botai").join("config.toml");
    write_minimal_config(&cwd_cfg, &repos_dir, "cwd-tpl", &[]);

    let explicit_cfg = tmp.path().join("explicit.toml");
    write_minimal_config(&explicit_cfg, &repos_dir, "explicit-tpl", &[]);

    let out = botai_cmd(&cwd, &home, &xdg, &appdata)
        .args(["--config", explicit_cfg.to_str().unwrap(), "list"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out);
    assert!(stdout.contains("explicit-tpl"), "stdout: {stdout}");
    assert!(
        !stdout.contains("cwd-tpl"),
        "--config must bypass CWD traversal: {stdout}"
    );
}

#[test]
fn test_cli_invalid_resolved_config_fails_fast() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");
    let appdata = tmp.path().join("appdata");
    let repos_dir = tmp.path().join("repos");
    let cwd = home.join("broken");
    fs::create_dir_all(cwd.join(".botai")).expect("create .botai dir");

    let default_cfg = default_config_path(&xdg, &appdata);
    write_minimal_config(&default_cfg, &repos_dir, "fallback-tpl", &[]);

    let bad_cfg = cwd.join(".botai").join("config.toml");
    fs::write(&bad_cfg, "default_agent = [broken toml").expect("write invalid config");

    botai_cmd(&cwd, &home, &xdg, &appdata)
        .arg("list")
        .assert()
        .failure()
        .stderr(predicate::str::contains("Failed to load configuration"))
        .stderr(predicate::str::contains("config.toml"));
}

#[test]
fn test_cli_edit_opens_resolved_ancestor_config() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");
    let appdata = tmp.path().join("appdata");
    let repos_dir = tmp.path().join("repos");
    let org_dir = home.join("org");
    let cwd = org_dir.join("sub");
    fs::create_dir_all(&cwd).expect("create cwd");

    let org_cfg = org_dir.join(".botai").join("config.toml");
    write_minimal_config(&org_cfg, &repos_dir, "org-tpl", &[]);

    #[cfg(unix)]
    let editor_arg = "sh -c 'echo \"# edited-by-test\" >> \"$1\"' --";
    #[cfg(windows)]
    let editor_arg = "cmd.exe /C type";

    let assert = botai_cmd(&cwd, &home, &xdg, &appdata)
        .args(["edit", "--editor", editor_arg])
        .assert()
        .success();

    #[cfg(windows)]
    assert.stdout(predicate::str::contains("[templates.org-tpl]"));

    #[cfg(unix)]
    {
        let _ = assert;
        let org_content = fs::read_to_string(&org_cfg).expect("read org config");
        assert!(
            org_content.contains("# edited-by-test"),
            "botai edit must open resolved ancestor config: {org_content}"
        );
    }
}

/// See `test_cli_traversal_stops_at_home_inclusive_and_falls_back_to_default` for platform gate rationale.
#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn test_cli_init_targets_default_path_even_with_ancestor_config() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");
    let appdata = tmp.path().join("appdata");
    let repos_dir = tmp.path().join("repos");
    let org_dir = home.join("org");
    let cwd = org_dir.join("sub");
    fs::create_dir_all(&cwd).expect("create cwd");

    let org_cfg = org_dir.join(".botai").join("config.toml");
    write_minimal_config(&org_cfg, &repos_dir, "org-tpl", &[]);

    let default_cfg = default_config_path(&xdg, &appdata);
    assert!(!default_cfg.exists());

    botai_cmd(&cwd, &home, &xdg, &appdata)
        .arg("init")
        .assert()
        .success();

    assert!(
        default_cfg.is_file(),
        "botai init must create platform default config"
    );
    let org_content = fs::read_to_string(&org_cfg).expect("read org config");
    assert!(
        org_content.contains("[templates.org-tpl]"),
        "botai init must leave resolved ancestor config untouched: {org_content}"
    );
    assert!(
        !org_content.contains("botai - Multi-Repo Workspace Orchestrator"),
        "botai init must not overwrite ancestor config: {org_content}"
    );
}

#[test]
fn test_cli_create_uses_traversed_config() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");
    let appdata = tmp.path().join("appdata");
    let repos_dir = tmp.path().join("repos");

    let source_repo = tmp.path().join("source_repo");
    init_git_repo(&source_repo);

    let work_dir = home.join("work");
    let cwd = work_dir.join("nested").join("dir");
    fs::create_dir_all(&cwd).expect("create nested cwd");

    let work_cfg = work_dir.join(".botai").join("config.toml");
    write_minimal_config(
        &work_cfg,
        &repos_dir,
        "work-stack",
        &[&source_repo.to_string_lossy()],
    );

    botai_cmd(&cwd, &home, &xdg, &appdata)
        .args(["create", "work-stack", "feat-cwd"])
        .assert()
        .success();

    let project_dir = cwd.join("feat-cwd");
    let agents_md = fs::read_to_string(project_dir.join("AGENTS.md")).expect("read AGENTS.md");
    assert!(
        agents_md.contains("work-stack"),
        "AGENTS.md must reference work-stack: {agents_md}"
    );
    assert!(
        project_dir.join("source_repo").join("README.md").is_file(),
        "worktree README.md must exist"
    );
    assert!(
        project_dir.join("source_repo").join(".git").exists(),
        "worktree .git pointer must exist"
    );
}

#[test]
fn test_tui_dynamic_config_resolution_switches_files_on_create_modify_corrupt_delete() {
    let tmp = TempDir::new().expect("tempdir");
    let parent = tmp.path().join("parent");
    let child = parent.join("child");
    fs::create_dir_all(&child).expect("create child dir");

    let repos_dir = tmp.path().join("repos");
    let parent_cfg_path = parent.join(".botai.toml");
    let child_cfg_path = child.join(".botai").join("config.toml");

    write_minimal_config(&parent_cfg_path, &repos_dir, "parent-tpl", &[]);

    let parent_cfg = Config::load_from_file(&parent_cfg_path).expect("load parent config");
    let mut dashboard =
        DashboardState::from_env(&parent_cfg, &child).with_config_path(&parent_cfg_path);
    dashboard.dynamic_config_resolution = true;

    let mut app_dashboard =
        DashboardState::from_env(&parent_cfg, &child).with_config_path(&parent_cfg_path);
    app_dashboard.dynamic_config_resolution = true;
    let mut app = TuiApp::new(SessionRegistry::new())
        .with_dashboard(app_dashboard)
        .with_config(parent_cfg)
        .with_config_path(&parent_cfg_path)
        .with_cwd(child.clone());
    app.dynamic_config_resolution = true;

    assert_eq!(dashboard.templates, vec!["parent-tpl".to_string()]);
    assert_eq!(
        app.dashboard.as_ref().unwrap().templates,
        vec!["parent-tpl".to_string()]
    );
    assert!(matches!(dashboard.reload_config(), Ok(false)));
    assert!(matches!(app.reload_config(), Ok(false)));

    // 1. Create child/.botai/config.toml -> switches cleanly without merging parent-tpl
    std::thread::sleep(Duration::from_millis(20));
    write_minimal_config(&child_cfg_path, &repos_dir, "child-tpl", &[]);

    assert!(matches!(dashboard.reload_config(), Ok(true)));
    assert_eq!(dashboard.templates, vec!["child-tpl".to_string()]);
    assert_eq!(dashboard.config_path, Some(child_cfg_path.clone()));

    assert!(matches!(app.reload_config(), Ok(true)));
    assert_eq!(
        app.dashboard.as_ref().unwrap().templates,
        vec!["child-tpl".to_string()]
    );
    assert_eq!(app.config_path, Some(child_cfg_path.clone()));
    assert!(app.config.templates.contains_key("child-tpl"));
    assert!(!app.config.templates.contains_key("parent-tpl"));

    // 2. Modify child/.botai/config.toml -> reloads to child-v2, then skips unchanged reload
    std::thread::sleep(Duration::from_millis(20));
    let v2_toml = format!(
        "default_agent = \"claude\"\nrepos_dir = \"{}\"\n\n[templates.child-v2]\ndescription = \"Updated child v2\"\nrepos = []\n",
        repos_dir.display().to_string().replace('\\', "/")
    );
    fs::write(&child_cfg_path, v2_toml).expect("write child v2 config");

    assert!(matches!(dashboard.reload_config(), Ok(true)));
    assert_eq!(dashboard.templates, vec!["child-v2".to_string()]);
    assert!(matches!(dashboard.reload_config(), Ok(false)));

    assert!(matches!(app.reload_config(), Ok(true)));
    assert_eq!(
        app.dashboard.as_ref().unwrap().templates,
        vec!["child-v2".to_string()]
    );
    assert!(matches!(app.reload_config(), Ok(false)));

    // 3. Corrupt child/.botai/config.toml -> returns Err and retains child-v2 across modal triggers
    std::thread::sleep(Duration::from_millis(20));
    fs::write(&child_cfg_path, "default_agent = [unclosed").expect("corrupt child config");

    assert!(dashboard.reload_config().is_err());
    assert_eq!(dashboard.templates, vec!["child-v2".to_string()]);
    dashboard.open_creation_modal();
    assert_eq!(
        dashboard
            .creation_modal
            .as_ref()
            .expect("dashboard creation modal opens")
            .templates,
        vec!["child-v2".to_string()]
    );

    assert!(app.reload_config().is_err());
    assert_eq!(
        app.dashboard.as_ref().unwrap().templates,
        vec!["child-v2".to_string()]
    );
    app.handle_dashboard_key(key(KeyCode::Char('n')));
    assert_eq!(
        app.dashboard
            .as_ref()
            .unwrap()
            .creation_modal
            .as_ref()
            .expect("app dashboard creation modal opens")
            .templates,
        vec!["child-v2".to_string()]
    );
    app.open_creation_modal();
    assert_eq!(
        app.creation_modal
            .as_ref()
            .expect("in-session creation modal opens")
            .templates,
        vec!["child-v2".to_string()]
    );

    // 4. Delete child/.botai/config.toml -> falls back dynamically to parent/.botai.toml
    fs::remove_file(&child_cfg_path).expect("delete child config");

    assert!(matches!(dashboard.reload_config(), Ok(true)));
    assert_eq!(dashboard.templates, vec!["parent-tpl".to_string()]);
    assert_eq!(dashboard.config_path, Some(parent_cfg_path.clone()));

    assert!(matches!(app.reload_config(), Ok(true)));
    assert_eq!(
        app.dashboard.as_ref().unwrap().templates,
        vec!["parent-tpl".to_string()]
    );
    assert_eq!(app.config_path, Some(parent_cfg_path));
    assert!(app.config.templates.contains_key("parent-tpl"));
    assert!(!app.config.templates.contains_key("child-v2"));
}
