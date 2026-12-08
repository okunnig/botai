#![forbid(unsafe_code)]

use anyhow::{bail, Context, Result};
use std::env;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};

use botai::cli::{resolve_cli_selected_repos, Cli, Commands};
use botai::config::{Config, UpdateConfig};
use botai::project::{ProjectBuilder, ProjectSetupEvent};
use botai::session::{
    ProjectSession, PtyConfig, PtySession, SessionRegistry, VtScreen, DEFAULT_VIEWPORT,
};
use botai::tui::{DashboardState, TuiApp};

const NO_CONFIG_DIR: &str =
    "Could not determine default configuration directory. Please specify --config <FILE>.";

fn main() -> Result<()> {
    botai::tui::install_panic_hook();
    let cli = Cli::parse_args();
    let show_notice = cli
        .command
        .as_ref()
        .is_some_and(Commands::shows_cli_update_notice);
    let config_override = cli.config.clone();

    let loaded = run(cli)?;
    if show_notice {
        print_cached_update_notice(loaded, config_override.as_deref());
    }
    Ok(())
}

/// Dispatches the parsed command, returning the `[update]` settings when the config was loaded.
fn run(cli: Cli) -> Result<Option<UpdateConfig>> {
    let command = match cli.command {
        Some(Commands::Init { force, stdout }) => {
            return cmd_init(cli.config.as_deref(), force, stdout).map(|()| None)
        }
        Some(Commands::Edit { editor }) => {
            return cmd_edit(cli.config.as_deref(), editor.as_deref()).map(|()| None)
        }
        // Before config load so a broken config cannot block an update.
        Some(Commands::Update {
            check,
            version,
            pre,
        }) => return cmd_update(check, version, pre).map(|()| None),
        other => other,
    };

    let cwd = env::current_dir().context("Failed to get current working directory")?;
    let config_path =
        Config::resolve_path_from_cwd(cli.config.as_deref(), &cwd).context(NO_CONFIG_DIR)?;
    let config = if config_path.exists() {
        Config::load_from_file(&config_path)
            .with_context(|| format!("Failed to load configuration from {config_path:?}"))?
    } else {
        Config::default()
    };
    let dynamic_resolution = cli.config.is_none();

    let result = match command {
        None => run_default_dashboard(&config, &config_path, cwd, dynamic_resolution),
        Some(Commands::Init { .. })
        | Some(Commands::Edit { .. })
        | Some(Commands::Update { .. }) => unreachable!(),
        Some(Commands::Create {
            template,
            project,
            agent,
            prompt,
            attach,
            include,
            exclude,
            all,
        }) => {
            let all_repos = config.resolve_template_repos(&template)?;
            let selected_repos = resolve_cli_selected_repos(
                &all_repos,
                include.as_deref(),
                exclude.as_deref(),
                all,
            )?;
            cmd_create(
                &config,
                &config_path,
                cwd,
                dynamic_resolution,
                &template,
                &project,
                agent.as_deref(),
                prompt.as_deref(),
                attach,
                selected_repos,
            )
        }
        Some(Commands::Sync { template }) => cmd_sync(&config, template.as_deref()),
        Some(Commands::Attach { project }) => {
            cmd_attach(&config, &config_path, cwd, dynamic_resolution, &project)
        }
        Some(Commands::List) => cmd_list(&config, &config_path, &cwd),
        Some(Commands::Destroy { project, force }) => {
            cmd_destroy(Some(&config), &cwd, &project, force)
        }
    };
    result.map(|()| Some(config.update))
}

/// Prints one stderr line when the cached startup check knows of a newer release.
///
/// Never touches the network: a background check would be killed when a short command exits.
/// `loaded` is `None` for commands that run before config load; the config is then read
/// best-effort, and only after the stderr check passes.
fn print_cached_update_notice(loaded: Option<UpdateConfig>, config_override: Option<&Path>) {
    use botai::update::{self, cache, version};

    if !io::stderr().is_terminal() {
        return;
    }
    let config = loaded.unwrap_or_else(|| {
        env::current_dir()
            .ok()
            .and_then(|cwd| Config::resolve_path_from_cwd(config_override, &cwd))
            .or_else(|| Config::resolve_path(config_override))
            .and_then(|path| Config::load_from_file(path).ok())
            .map(|config| config.update)
            .unwrap_or_default()
    });
    let current = version::current();
    if !update::startup_check_enabled(current, &config, |k| env::var(k).ok()) {
        return;
    }
    let Some(path) = cache::default_path() else {
        return;
    };
    if let Some(status) = update::cached_update(current, cache::read(&path).as_ref()) {
        eprintln!("{}", update::cli_notice_text(&status));
    }
}

/// `botai init [--force] [--stdout]`
fn cmd_init(config_override: Option<&Path>, force: bool, stdout: bool) -> Result<()> {
    if stdout {
        print!("{}", Config::default_template());
        return Ok(());
    }

    let target_path = Config::resolve_path(config_override).context(NO_CONFIG_DIR)?;

    Config::init_file(&target_path, force)
        .with_context(|| format!("Failed to initialize configuration at {target_path:?}"))?;

    println!("Initialized botai configuration at: {target_path:?}");
    Ok(())
}

/// `botai edit [--editor <cmd>]`
fn cmd_edit(config_override: Option<&Path>, editor_override: Option<&str>) -> Result<()> {
    let cwd = env::current_dir().context("Failed to get current working directory")?;
    let target_path =
        Config::resolve_path_from_cwd(config_override, &cwd).context(NO_CONFIG_DIR)?;

    if !target_path.exists() {
        Config::init_file(&target_path, false)
            .with_context(|| format!("Failed to initialize configuration at {target_path:?}"))?;
    }

    let editor_cmd = botai::config::resolve_editor(editor_override)?;
    let status = botai::config::run_editor(&editor_cmd, &target_path)?;

    let exit_code = status
        .code()
        .unwrap_or(if status.success() { 0 } else { 1 });
    if exit_code != 0 {
        std::process::exit(exit_code);
    }

    Ok(())
}

/// `botai update [--check] [--version <TAG>] [--pre]`
fn cmd_update(check: bool, tag: Option<String>, pre: bool) -> Result<()> {
    use botai::update::{self, version, Client, ReleaseQuery};

    let current = version::current();
    let client = Client::from_env(update::UPDATE_COMMAND_TIMEOUT);
    let query = match (tag, pre) {
        (Some(tag), _) => ReleaseQuery::Tag(tag),
        (None, true) => ReleaseQuery::LatestIncludingPrerelease,
        (None, false) => ReleaseQuery::Latest,
    };

    if check {
        let status = update::check_latest(&client, &query, current)?;
        println!("Current version: {current}");
        println!("Latest version:  {}", status.latest);
        if status.update_available() {
            println!("Update available. Run `botai update` to install it.");
        } else {
            println!("botai is up to date.");
        }
        return Ok(());
    }

    let target = update::install::current_exe()?;
    let Some(release) = update::release_to_install(&client, &query, current)? else {
        println!("botai {current} is already up to date.");
        return Ok(());
    };
    if !version::is_release_build(current) {
        eprintln!(
            "warning: botai {current} is a source build; `botai update` replaces it with the prebuilt release binary."
        );
    }
    let to = update::install_release(&client, release, &target)?;
    println!("Updated botai {current} -> {to}");
    Ok(())
}

/// `botai sync [template]`
fn cmd_sync(config: &Config, template_filter: Option<&str>) -> Result<()> {
    let repos_dir = config.resolved_repos_dir();
    println!("=== botai Repository Sync ===");
    println!("Central Repos Directory: {repos_dir:?}");

    let templates_to_sync: Vec<&str> = match template_filter {
        Some(tpl_name) => {
            if !config.templates.contains_key(tpl_name) {
                bail!("Template '{tpl_name}' not found in configuration");
            }
            vec![tpl_name]
        }
        None => {
            let mut keys: Vec<&str> = config.templates.keys().map(|s| s.as_str()).collect();
            keys.sort();
            keys
        }
    };

    if templates_to_sync.is_empty() {
        println!("No templates configured to sync.");
        return Ok(());
    }

    for tpl_name in templates_to_sync {
        println!("\n--- Template: {tpl_name} ---");
        let resolved = config.resolve_template_repos(tpl_name)?;
        for repo in resolved {
            if !repo.exists_locally() {
                if let Some(url) = &repo.clone_url {
                    println!("  [clone] Cloning '{}' from {}...", repo.name, url);
                    botai::git::clone_repo(url, &repo.local_path).with_context(|| {
                        format!("Failed to clone repository '{}' from '{}'", repo.name, url)
                    })?;
                    println!("  ✓ Cloned {} into {:?}", repo.name, repo.local_path);
                } else {
                    eprintln!(
                        "  ✗ Local repository not found at {:?} (no remote clone URL configured)",
                        repo.local_path
                    );
                }
            } else {
                print!("  [fetch] Fetching updates for '{}'...", repo.name);
                if let Err(e) = botai::git::fetch_repo(&repo.local_path) {
                    println!(" (fetch failed: {e}, using cached branch)");
                } else {
                    println!(" ✓ Updated");
                }
            }
        }
    }

    println!("\nSynchronization completed successfully.");
    Ok(())
}

/// Default action: launches interactive TUI dashboard / multiplexer.
fn run_default_dashboard(
    config: &Config,
    config_path: &Path,
    cwd: PathBuf,
    dynamic_resolution: bool,
) -> Result<()> {
    let dashboard = DashboardState::from_env(config, &cwd)
        .with_config_path(config_path)
        .with_dynamic_config_resolution(dynamic_resolution);
    let registry = SessionRegistry::new();
    let mut app = TuiApp::new(registry)
        .with_dashboard(dashboard)
        .with_config(config.clone())
        .with_config_path(config_path)
        .with_dynamic_config_resolution(dynamic_resolution)
        .with_cwd(cwd)
        .with_update_check(botai::update::spawn_startup_check(&config.update));
    let mut stdout = io::stdout();
    app.run(&mut stdout)?;
    Ok(())
}

/// `botai create <template> <project> [--agent <agent>] [--prompt <prompt>] [--include <repos>] [--exclude <repos>] [--all] [--attach]`
#[allow(clippy::too_many_arguments)]
fn cmd_create(
    config: &Config,
    config_path: &Path,
    cwd: PathBuf,
    dynamic_resolution: bool,
    template_name: &str,
    project_name: &str,
    agent_override: Option<&str>,
    prompt: Option<&str>,
    attach: bool,
    selected_repos: Vec<String>,
) -> Result<()> {
    let (term_cols, term_rows) = terminal_viewport();

    let mut builder = ProjectBuilder::new(config.clone(), template_name, project_name)
        .with_cwd(cwd.clone())
        .with_viewport(term_cols, term_rows)
        .with_selected_repos(selected_repos);

    if let Some(agent) = agent_override {
        builder = builder.with_agent(agent);
    }
    if let Some(p) = prompt {
        builder = builder.with_prompt(p);
    }

    if !attach {
        let progress_sink = |event: ProjectSetupEvent| match event {
            ProjectSetupEvent::Log(msg) => {
                println!("{msg}");
            }
            ProjectSetupEvent::Error(err) => {
                eprintln!("✗ Error: {err}");
            }
            _ => {}
        };

        let (project_dir, _) = builder
            .create_workspace(progress_sink)
            .with_context(|| format!("Failed to create project '{project_name}'"))?;

        println!(
            "✓ Project '{project_name}' created successfully at {}!",
            project_dir.display()
        );
        println!(
            "Hint: Run 'botai attach {project_name}' to launch the agent session or run 'botai' to open the interactive dashboard."
        );
        return Ok(());
    }

    // Stream step and log progress directly to stdout
    let progress_sink = |event: ProjectSetupEvent| match event {
        ProjectSetupEvent::Step {
            current,
            total,
            message,
        } => {
            println!("[{current}/{total}] {message}");
        }
        ProjectSetupEvent::Log(msg) => {
            println!("{msg}");
        }
        ProjectSetupEvent::Success => {
            println!("✓ Project setup completed successfully!");
        }
        ProjectSetupEvent::Error(err) => {
            eprintln!("✗ Error: {err}");
        }
    };

    let (ps, pty, vt) = builder
        .build(progress_sink)
        .with_context(|| format!("Failed to create project '{project_name}'"))?;

    run_tui(config, config_path, cwd, dynamic_resolution, ps, pty, vt)
}

/// `botai attach <project>`
fn cmd_attach(
    config: &Config,
    config_path: &Path,
    cwd: PathBuf,
    dynamic_resolution: bool,
    project_name: &str,
) -> Result<()> {
    let project_dir = cwd.join(project_name);

    if !project_dir.exists() {
        bail!("Project directory '{project_dir:?}' does not exist.");
    }

    let project_dir = dunce::canonicalize(&project_dir).unwrap_or(project_dir);

    let template_name = botai::project::extract_template_name_from_agents_md(&project_dir);
    let agent_name = template_name
        .as_deref()
        .and_then(|t| config.get_template(t))
        .and_then(|t| t.default_agent.as_deref())
        .unwrap_or(&config.default_agent);

    let agent = config
        .get_agent(agent_name)
        .with_context(|| format!("Agent '{agent_name}' not found"))?;

    let (term_cols, term_rows) = terminal_viewport();

    let mut pty_config = PtyConfig::new(&agent.command, &project_dir)
        .with_args(agent.args.clone())
        .with_dimensions(term_cols, term_rows);

    for (k, v) in &agent.env {
        pty_config = pty_config.with_env(k, v);
    }
    if let Some(tpl) = template_name
        .as_deref()
        .and_then(|t| config.get_template(t))
    {
        for (k, v) in &tpl.env {
            pty_config = pty_config.with_env(k, v);
        }
    }

    let pty = PtySession::spawn(pty_config)?;
    let vt = VtScreen::new(term_cols, term_rows);
    let ps = ProjectSession::new(
        project_name,
        template_name.as_deref().unwrap_or("attached"),
        agent_name,
    );

    run_tui(config, config_path, cwd, dynamic_resolution, ps, pty, vt)
}

/// Returns the terminal size available to a PTY session, reserving one row for the status bar.
fn terminal_viewport() -> (u16, u16) {
    crossterm::terminal::size()
        .map(|(c, r)| (c, r.saturating_sub(1).max(1)))
        .unwrap_or(DEFAULT_VIEWPORT)
}

/// Registers a single session and runs the TUI multiplexer until exit.
fn run_tui(
    config: &Config,
    config_path: &Path,
    cwd: PathBuf,
    dynamic_resolution: bool,
    ps: ProjectSession,
    pty: PtySession,
    vt: VtScreen,
) -> Result<()> {
    let mut registry = SessionRegistry::new();
    registry.add(ps, pty, vt)?;

    let mut app = TuiApp::new(registry)
        .with_config(config.clone())
        .with_config_path(config_path)
        .with_dynamic_config_resolution(dynamic_resolution)
        .with_cwd(cwd)
        .with_update_check(botai::update::spawn_startup_check(&config.update));
    let mut stdout = io::stdout();
    app.run(&mut stdout)?;

    Ok(())
}

/// `botai list`
fn cmd_list(config: &Config, config_path: &Path, cwd: &Path) -> Result<()> {
    println!("=== botai Configuration ===");
    if config_path.is_file() {
        println!("Config File: {config_path:?}");
    } else {
        println!("Config File: {config_path:?} (not found, using defaults)");
    }
    println!("Default Agent: {}", config.default_agent);
    println!("Central Repos Directory: {:?}", config.resolved_repos_dir());

    println!("\n=== Configured Templates ===");
    if config.templates.is_empty() {
        println!("  (None configured)");
    } else {
        let mut template_names: Vec<&str> = config.templates.keys().map(String::as_str).collect();
        template_names.sort();
        for name in template_names {
            let Some(tpl) = config.get_template(name) else {
                continue;
            };
            println!("- Template: {name}");
            if let Some(desc) = &tpl.description {
                println!("  Description: {desc}");
            }
            if let Some(agent) = &tpl.default_agent {
                println!("  Default Agent: {agent}");
            }
            println!("  Repositories:");
            match config.resolve_template_repos(name) {
                Ok(resolved) => {
                    for repo in resolved {
                        let status = if repo.exists_locally() {
                            if repo.clone_url.is_some() {
                                "[cached in repos_dir]"
                            } else {
                                "[local path]"
                            }
                        } else if repo.clone_url.is_some() {
                            "[missing - will auto-clone]"
                        } else {
                            "[missing local path]"
                        };
                        println!("    • {} -> {:?} {}", repo.name, repo.local_path, status);
                    }
                }
                Err(e) => {
                    println!("    (Configuration error: {e})");
                }
            }
        }
    }

    println!("\n=== Configured Agents ===");
    println!("Default Agent: {}", config.default_agent);
    for (name, agent) in &config.agents {
        println!("- {}: {} {:?}", name, agent.command, agent.args);
    }

    println!("\n=== Local Projects in CWD ===");
    let mut found_projects = 0;
    if let Ok(entries) = fs::read_dir(cwd) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("AGENTS.md").exists() {
                found_projects += 1;
                println!("- Project: {:?}", path.file_name().unwrap());
            }
        }
    }
    if found_projects == 0 {
        println!("  (No active project directories found in current directory)");
    }

    Ok(())
}

/// `botai destroy <project> [--force]`
fn cmd_destroy(config: Option<&Config>, cwd: &Path, project_name: &str, force: bool) -> Result<()> {
    let progress_sink = |event: botai::project::ProjectDestroyEvent| match event {
        botai::project::ProjectDestroyEvent::Step {
            current,
            total,
            message,
        } => {
            println!("[{current}/{total}] {message}");
        }
        botai::project::ProjectDestroyEvent::Log(msg) => {
            println!("{msg}");
        }
        botai::project::ProjectDestroyEvent::Success => {
            println!("✓ Successfully destroyed project '{project_name}' and cleaned up worktrees.");
        }
        botai::project::ProjectDestroyEvent::Error(err) => {
            eprintln!("✗ Error: {err}");
        }
    };
    botai::project::destroy_project_workspace_with_progress(
        config,
        cwd,
        project_name,
        force,
        progress_sink,
    )?;
    Ok(())
}
