//! Command dispatch and rendering for terminal and machine-readable output.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Instant;

use tokio::sync::watch;

use super::{Cli, Command, Flags, FleetArgs, FleetCommand, GroupCommand, ListSort, ListView, RecipeCommand, Setting};
use crate::catalog::{self, Catalog, RecipeStatus};
use crate::config::Config;
use crate::detect;
use crate::engine::{self, EngineContext, RunRequest, channels, history, prefs, report, selfupdate};
use crate::error::{AiupError, Result};
use crate::fleet::{self, FleetOptions};
use crate::model::PlatformKind;
use crate::paths::Paths;
use crate::platform::{self, term};
use crate::tui::{self, catalog_view as picker, fleet_view};

pub async fn run(cli: Cli) -> Result<()> {
    let started = Instant::now();
    let mut config = Config::from_env();
    if let Some(seconds) = cli.flags.heartbeat_seconds {
        config.heartbeat_seconds = seconds;
    }
    config.no_color |= cli.flags.plain || cli.flags.json || cli.flags.events_jsonl;
    if cli.flags.timings {
        config.profile = Some("1".into());
    }
    let result = dispatch(&cli, config).await;
    if cli.flags.timings {
        eprintln!("aiup: elapsed {:.3}s", started.elapsed().as_secs_f64());
    }
    result
}

async fn dispatch(cli: &Cli, config: Config) -> Result<()> {
    let flags = &cli.flags;
    let default = Command::Update;
    let command = cli.command.as_ref().unwrap_or(&default);
    if flags.events_jsonl && !fleet::is_detached_worker() {
        let paths = Paths::resolve(&config)?;
        let id = flags.run_id.clone().unwrap_or_else(crate::timeutil::new_uuid_v4);
        let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
        if flags.run_id.is_none() {
            args.splice(0..0, [OsString::from("--run-id"), OsString::from(id.as_str())]);
        }
        return finish(fleet::run_detached(&paths, &id, &args).await?, "run");
    }

    match command {
        Command::Version if flags.events_jsonl => {
            let paths = Paths::resolve(&config)?;
            let sink = read_events_sink(&paths, flags, "version")?;
            return finish_read_events(sink, Ok((crate::AIUP_VERSION.into(), 0, 0)), Instant::now());
        }
        Command::Version => return output(&format!("{}\n", crate::AIUP_VERSION)),
        Command::Welcome => return output(concat!(
            "aiup updates the tools you already use.\n\n",
            "aiup list       Browse tools and see which ones are installed.\n",
            "aiup check      See which updates are ready.\n",
            "aiup            Update installed tools.\n",
            "aiup doctor     Find installation and PATH conflicts.\n",
            "aiup fleet      Run aiup across your fleet.\n",
            "aiup help       Show all commands and options.\n",
        )),
        Command::Project { dir } => return project(dir).await,
        Command::Catalog { markdown, contracts, sync_docs } => {
            return catalog_command(&config, flags, *markdown, *contracts, *sync_docs);
        }
        Command::SetupPath { dirs } => return setup_path(&config, flags, dirs),
        _ => (),
    }

    let paths = Paths::resolve(&config)?;
    match command {
        Command::Attach { id, from_seq, wait } => {
            return finish(fleet::attach_run(&paths, id, *from_seq, *wait).await?, "attached run");
        }
        Command::Fleet(args) => return fleet_command(&config, &paths, flags, args).await,
        Command::Preferences | Command::Exclude { .. } | Command::Include { .. }
        | Command::Hold { .. } | Command::Unhold { .. } | Command::Settings { .. }
        | Command::Group { command: GroupCommand::Set { .. } | GroupCommand::Remove { .. } } => {
            return preferences(&config, &paths, flags.dry_run, command);
        }
        Command::Recipe { command } => return recipes(&paths, flags.dry_run, command.as_ref()),
        Command::SelfUpdate { check } => return self_update(&config, &paths, *check || flags.dry_run).await,
        Command::History { tool, latest } => {
            return output(&history::render_history(&paths, tool.as_deref(), *latest)?);
        }
        Command::Logs { tool } => {
            return term::page_text(&history::read_logs(&paths, tool.as_deref())?, config.no_pager);
        }
        _ => (),
    }

    let interactive = !flags.json && !flags.events_jsonl
        && term::is_tty_stdin() && term::is_tty_stderr();
    let mut ctx = EngineContext::build(
        config, interactive, flags.no_sudo, flags.dry_run, flags.force, flags.refresh, false,
    )?;
    if let Some(category) = &flags.category {
        if ctx.catalog.category(category).is_none()
            && !matches!(category.as_str(), "homebrew" | "homebrew/casks" | "homebrew/fonts"
                | "homebrew/formulae" | "homebrew/libraries" | "homebrew/recommended" | "homebrew/available")
            && !category.strip_prefix("packages/").is_some_and(|manager| ctx.registry.get(manager).is_some())
        {
            return Err(AiupError::Usage(format!("unknown category '{category}'")));
        }
    }

    if flags.events_jsonl && matches!(command,
        Command::Check { .. } | Command::Plan { .. } | Command::Doctor { .. }
        | Command::Attention | Command::Group { command: GroupCommand::Check { .. } })
    {
        return readonly_events(&ctx, flags, command).await;
    }

    match command {
        Command::Update => update(&mut ctx, flags, "update", Vec::new(), true, false).await,
        Command::Only { tools } => update(&mut ctx, flags, "only", tools.clone(), false, false).await,
        Command::NpmUpdate => update(&mut ctx, flags, "npm-update", vec!["npm".into()], true, false).await,
        Command::Resume | Command::Retry => {
            let resume = matches!(command, Command::Resume);
            let tools = if resume { history::resume_targets(&paths)? } else { history::retry_targets(&paths)? };
            if tools.is_empty() && !flags.json && !flags.events_jsonl {
                return output("No unfinished or failed tools in saved runs.\n");
            }
            if tools.is_empty() {
                return empty_update(flags, if resume { "resume" } else { "retry" }, &ctx);
            }
            update(&mut ctx, flags, if resume { "resume" } else { "retry" }, tools, resume, false).await
        }
        Command::Check { tools } => check(&ctx, flags, tools, false, false).await,
        Command::Plan { all, tools } => check(&ctx, flags, tools, true, *all).await,
        Command::System { yes } => system(&mut ctx, flags, *yes).await,
        Command::Group { command: GroupCommand::Run { name } | GroupCommand::Check { name } } => {
            let tools = ctx.prefs.groups.get(name).cloned().filter(|group| !group.is_empty())
                .ok_or_else(|| AiupError::Usage(format!("group '{name}' is missing or empty")))?;
            if matches!(command, Command::Group { command: GroupCommand::Check { .. } }) {
                check(&ctx, flags, &tools, false, false).await
            } else {
                update(&mut ctx, flags, "group", tools, true, false).await
            }
        }
        Command::List { detected: true } => inventory(&ctx, true).await,
        Command::List { detected: false } => browse(&mut ctx, flags, picker::Mode::Browse).await,
        Command::Install { tools } | Command::Remove { tools } => {
            let removing = matches!(command, Command::Remove { .. });
            let mode = if removing { picker::Mode::Remove } else { picker::Mode::Install };
            if tools.is_empty() {
                browse(&mut ctx, flags, mode).await
            } else {
                update(&mut ctx, flags, if removing { "remove" } else { "install" },
                    tools.clone(), removing, false).await
            }
        }
        Command::Inventory => inventory(&ctx, flags.plain).await,
        Command::Doctor { details, fix, sudo_setup } => doctor(&ctx, *details, *fix, *sudo_setup).await,
        Command::Owners => owners(&ctx, false).await,
        Command::Duplicates => owners(&ctx, true).await,
        Command::Attention => attention(&ctx).await,
        Command::Coverage { all, new } => coverage(&ctx, *all, *new).await,
        Command::Docs { print, tool } => docs(&ctx.catalog, tool, *print),
        Command::Explain { tool } | Command::Preview { tool } => explain(&ctx, tool).await,
        Command::Channel { policy, tool, channel } => {
            channel_command(&ctx, policy.as_deref(), tool.as_deref(), channel.as_deref()).await
        }
        Command::Export { file } => {
            let file = if flags.dry_run { None } else { file.as_deref() };
            output(&engine::export_state(&ctx, file).await?)
        }
        Command::Import { file } => output(&engine::import_state(&mut ctx, file, flags.dry_run).await?),
        Command::Cleanup { target, apply } => cleanup(&ctx, target, *apply && !flags.dry_run).await,
        Command::Notify { always } => notify(&ctx, *always).await,
        _ => unreachable!("handled before building engine context"),
    }
}

fn output(text: &str) -> Result<()> {
    term::page_text(text, true)
}

fn finish(code: i32, command: &str) -> Result<()> {
    match code {
        0 => Ok(()),
        2 => Err(AiupError::Usage(format!("{command} rejected its arguments"))),
        130 => Err(AiupError::Interrupted),
        _ => Err(AiupError::Other(format!("{command} finished with errors"))),
    }
}

async fn update(
    ctx: &mut EngineContext,
    flags: &Flags,
    mode: &str,
    tools: Vec<String>,
    no_install: bool,
    yes: bool,
) -> Result<()> {
    let request = RunRequest {
        mode: mode.into(),
        tools,
        no_install: no_install || flags.no_install,
        system_only: mode == "system",
        yes,
        json: flags.json,
        verbose: flags.verbose,
        show_unchanged: flags.show_unchanged,
        events_jsonl: flags.events_jsonl,
        run_id: flags.run_id.clone(),
        defer_transport_last: false,
    };
    let result = engine::run_update(ctx, &request).await?;
    if flags.json {
        output(&report::render_run_json(&result)?)?;
    } else if !flags.events_jsonl {
        output(&report::render_run_table(&result, term::use_color(ctx.config.no_color), flags.show_unchanged))?;
    }
    finish(if result.interrupted { 130 } else { result.exit_code }, "run")
}

async fn system(ctx: &mut EngineContext, flags: &Flags, yes: bool) -> Result<()> {
    if yes || ctx.prefs.system == "auto" || flags.dry_run {
        return update(ctx, flags, "system", Vec::new(), true, yes).await;
    }
    let can_confirm = !flags.json && !flags.events_jsonl && term::is_tty_stdin() && term::is_tty_stderr();
    if can_confirm && engine::confirm("Run a full system upgrade? [y/N] ")? {
        return update(ctx, flags, "system", Vec::new(), true, true).await;
    }
    let result = if can_confirm {
        Ok(("Nothing changed.".into(), 0, 0))
    } else if flags.json {
        Err(AiupError::Other("aiup system --json needs --yes".into()))
    } else {
        Err(AiupError::Other("aiup system needs a terminal or --yes".into()))
    };
    if flags.events_jsonl {
        let sink = read_events_sink(&ctx.paths, flags, "system")?;
        return finish_read_events(sink, result, Instant::now());
    }
    let summary = engine::RunReport {
        schema: report::RUN_SCHEMA.into(),
        mode: "system".into(),
        platform: ctx.provider_ctx.platform.to_string(),
        exit_code: result.as_ref().err().map_or(0, AiupError::exit_code),
        note: match &result {
            Ok((note, _, _)) => note.clone(),
            Err(error) => error.to_string(),
        },
        ..engine::RunReport::default()
    };
    if flags.json {
        output(&report::render_run_json(&summary)?)?;
    } else if result.is_ok() {
        output(&format!("{}\n", summary.note))?;
    }
    result.map(|_| ())
}

async fn check(ctx: &EngineContext, flags: &Flags, tools: &[String], plan: bool, all: bool) -> Result<()> {
    let result = engine::run_check(ctx, tools, plan || tools.is_empty(), plan).await?;
    if flags.json {
        output(&report::render_check_json(&result)?)?;
    } else {
        output(&report::render_check_table(&result, term::use_color(ctx.config.no_color), flags.show_unchanged || all))?;
    }
    if result.interrupted { return Err(AiupError::Interrupted); }
    Ok(())
}

fn catalog_command(config: &Config, flags: &Flags, markdown: bool, contracts: bool, sync: bool) -> Result<()> {
    if sync {
        let current = std::env::current_dir()?;
        let repo = current.ancestors().find(|dir| {
            dir.join("macos/catalog/manifest.tsv").is_file() && dir.join("showcase.json").is_file()
        }).ok_or_else(|| AiupError::Usage("run catalog --sync-docs from the aiup checkout".into()))?;
        if flags.dry_run {
            return output(&format!("Would sync public docs in {}\n", repo.display()));
        }
        let source = catalog::load_from_dir(repo)?;
        let report = catalog::export::sync_public_docs(&source, repo)?;
        for file in report.updated_files {
            output(&format!("Updated {}\n", file.display()))?;
        }
        return Ok(());
    }
    let source = catalog::load_arc(config)?;
    let platform = flags.platform.map_or_else(|| {
        let current = PlatformKind::current();
        (current != PlatformKind::MacOs).then_some(current)
    }, |filter| filter.platform());
    let text = if markdown {
        catalog::export_markdown(&source, platform)
    } else if contracts {
        catalog::export_contracts_tsv(&source)
    } else {
        catalog::export_json(&source, platform)?
    };
    output(&text)
}

fn setup_path(config: &Config, flags: &Flags, dirs: &[PathBuf]) -> Result<()> {
    if flags.dry_run || config.no_modify_path {
        for dir in dirs {
            output(&format!("PATH directory: {}\n", dir.display()))?;
        }
        return Ok(());
    }
    for message in platform::setup_path(dirs)? {
        output(&format!("{message}\n"))?;
    }
    Ok(())
}

async fn project(dir: &Path) -> Result<()> {
    #[derive(serde::Deserialize)]
    struct Package {
        #[serde(default)]
        dependencies: BTreeMap<String, String>,
        #[serde(rename = "devDependencies", default)]
        dev_dependencies: BTreeMap<String, String>,
    }
    let file = dir.join("package.json");
    let manifest = tokio::fs::read(&file).await
        .map_err(|error| AiupError::Other(format!("could not read {}: {error}", file.display())))?;
    let package: Package = serde_json::from_slice(&manifest)?;
    let mut text = format!("{}\n", file.display());
    for (heading, dependencies) in [
        ("Dependencies", package.dependencies), ("Dev dependencies", package.dev_dependencies),
    ] {
        let _ = writeln!(text, "{heading}");
        if dependencies.is_empty() { text.push_str("  None\n"); }
        for (name, version) in dependencies {
            let _ = writeln!(text, "  {}  {}", safe(&name), safe(&version));
        }
    }
    output(&text)
}

fn preferences(config: &Config, paths: &Paths, dry_run: bool, command: &Command) -> Result<()> {
    let mut preferences = prefs::load_preferences(paths)?;
    match command {
        Command::Preferences | Command::Settings { command: None } => {
            return output(&prefs::format_preferences(&preferences));
        }
        Command::Exclude { tool } | Command::Include { tool }
        | Command::Hold { tool, .. } | Command::Unhold { tool } => {
            let catalog = catalog::load_arc(config)?;
            let id = catalog.resolve_id(tool).unwrap_or(tool);
            match command {
                Command::Exclude { .. } => prefs::exclude_tool(&mut preferences, id)?,
                Command::Include { .. } => prefs::include_tool(&mut preferences, id)?,
                Command::Hold { date, .. } => prefs::hold_tool(&mut preferences, id, date)?,
                Command::Unhold { .. } => prefs::unhold_tool(&mut preferences, id)?,
                _ => unreachable!(),
            }
        }
        Command::Group { command: GroupCommand::Set { name, tools } } => {
            let catalog = catalog::load_arc(config)?;
            let tools: Vec<_> = tools.iter().map(|tool| catalog.resolve_id(tool).unwrap_or(tool).to_owned()).collect();
            prefs::set_group(&mut preferences, name, &tools)?;
        }
        Command::Group { command: GroupCommand::Remove { name } } => prefs::remove_group(&mut preferences, name)?,
        Command::Settings { command: Some(Setting::Updater { tool, path }) } => {
            let (Some(tool), Some(path)) = (tool, path) else {
                return output(&prefs::format_preferences(&preferences));
            };
            let catalog = catalog::load_arc(config)?;
            let Some(id) = catalog.resolve_id(tool) else {
                return Err(AiupError::Usage(format!("unknown catalog tool '{tool}'")));
            };
            prefs::set_updater(&mut preferences, id, path)?;
        }
        Command::Settings { command: Some(setting) } => {
            let (key, value) = match setting {
                Setting::Cleanup { value } => ("cleanup".into(), value.as_str()),
                Setting::System { value } => ("system".into(), value.as_str()),
                Setting::Mas { value } => ("mas".into(), value.as_str()),
                Setting::Aur { value } => ("aur".into(), value.as_str()),
                Setting::Recipes { value } => ("recipes".into(), value.as_str()),
                Setting::Sudo { value: Some(value) } => ("sudo".into(), value.as_str()),
                Setting::Sudo { value: None } => return output(&format!("{}\n", preferences.sudo)),
                Setting::Extras { manager: Some(manager), value: Some(value) } => {
                    (format!("extras:{manager}"), value.as_str())
                }
                Setting::Extras { manager: None, value: None } => {
                    return output(&prefs::format_preferences(&preferences));
                }
                Setting::Extras { .. } => {
                    return Err(AiupError::Usage("expected: aiup settings extras MANAGER auto|report|off".into()));
                }
                Setting::Updater { .. } => unreachable!("updater settings are handled above"),
            };
            prefs::set_setting(&mut preferences, &key, value)?;
        }
        _ => unreachable!("other preference commands are dispatched separately"),
    }
    if !dry_run {
        prefs::save_preferences(paths, &preferences)?;
    }
    output(&prefs::format_preferences(&preferences))
}

fn recipes(paths: &Paths, dry_run: bool, command: Option<&RecipeCommand>) -> Result<()> {
    let platform = PlatformKind::current();
    match command {
        Some(RecipeCommand::Path) => output(&format!("{}\n", paths.recipes_file().display())),
        Some(RecipeCommand::Add { id }) => {
            if dry_run {
                return output(&catalog::render_template(id, platform));
            }
            let path = catalog::add_recipe_template(paths, id, platform)?;
            output(&format!("Added {id} to {}\n", path.display()))
        }
        Some(RecipeCommand::Approve { id }) => {
            let enabled = prefs::load_preferences(paths)?.recipes != "off";
            let entries = catalog::load_recipes(paths, platform, enabled)?;
            if let Some(id) = id {
                if !entries.iter().any(|entry| entry.id == *id) {
                    return Err(AiupError::Usage(format!("unknown recipe '{id}'")));
                }
            }
            let mut pending = entries.into_iter().filter(|entry| {
                id.as_ref().is_none_or(|id| entry.id == *id)
                    && matches!(entry.status, RecipeStatus::New | RecipeStatus::Changed)
            }).peekable();
            if pending.peek().is_none() {
                return output("No new or changed recipes to approve.\n");
            }
            if dry_run {
                for entry in pending {
                    output(&format!("Would review {} for approval\n", entry.id))?;
                }
                return Ok(());
            }
            if !term::is_tty_stdin() || !term::is_tty_stderr() {
                return Err(AiupError::Usage("recipe approval needs a terminal".into()));
            }
            for entry in pending {
                eprintln!("{}", crate::redact::sanitize_and_redact(&entry.raw_block));
                if engine::confirm(&format!("Approve recipe {}? [y/N] ", entry.id))? {
                    catalog::approve_recipe(paths, &entry.id, &entry.digest)?;
                    output(&format!("Approved {}\n", entry.id))?;
                }
            }
            Ok(())
        }
        _ => {
            let enabled = prefs::load_preferences(paths)?.recipes != "off";
            let entries = catalog::load_recipes(paths, platform, enabled)?;
            if entries.is_empty() { return output("No local recipes.\n"); }
            for entry in entries {
                output(&format!("{}  {}\n", entry.id, safe(&entry.status.to_string())))?;
            }
            Ok(())
        }
    }
}

fn docs(catalog: &Catalog, tool: &str, print: bool) -> Result<()> {
    let entry = catalog.get(tool).ok_or_else(|| AiupError::Usage(format!("unknown tool '{tool}'")))?;
    if entry.docs.is_empty() {
        return Err(AiupError::Other(format!("no documentation URL for {}", entry.id)));
    }
    if print { output(&format!("{}\n", entry.docs)) } else { platform::open_url(&entry.docs) }
}

async fn explain(ctx: &EngineContext, tool: &str) -> Result<()> {
    let entry = ctx.catalog.get(tool);
    let id = entry.map_or(tool, |entry| entry.id.as_str());
    let (target, installed, channel_note) = if let Some(entry) = entry {
        let resolution = channels::resolve_channel(ctx, entry).await;
        (resolution.target, resolution.installed, resolution.note)
    } else if let Some(target) = engine::plan::direct_target(id) {
        let provider = ctx.registry.get(&target.channel);
        let installed = match provider {
            Some(provider) => provider.installed(&ctx.provider_ctx, &target).await?,
            None => None,
        };
        (Some(target), installed, String::new())
    } else {
        let inventory = collect_inventory(ctx).await?;
        let item = inventory.items.iter().find(|item| item.id == tool)
            .ok_or_else(|| AiupError::Usage(format!("unknown tool '{tool}'")))?;
        let path = item.path.as_ref().map_or_else(|| "-".into(), |path| safe(&path.display().to_string()));
        let version = if item.version.is_empty() { "-".into() } else { safe(&item.version) };
        return output(&format!(
            "{} ({})\nInstalled: {version}\nChannel: {}\nPath: {path}\nCommands: {}\nStatus: Detected only\n",
            safe(&item.name), safe(&item.id), safe(&item.owner), safe(&item.commands.join(", ")),
        ));
    };
    let report = engine::run_check(ctx, &[id.to_owned()], false, false).await?;
    if report.interrupted { return Err(AiupError::Interrupted); }
    let check = report.tools.iter().find(|row| row.tool == id);
    let latest = if installed.is_none() {
        let provider = target.as_ref().and_then(|target| {
            ctx.registry.get(&target.channel).map(|provider| (provider, target))
        });
        match provider {
            Some((provider, target)) => provider.latest(&ctx.provider_ctx, target).await
                .ok().flatten().map_or_else(String::new, |release| release.version),
            None => String::new(),
        }
    } else {
        check.map_or_else(String::new, |row| row.latest.clone())
    };
    let label = entry.map_or(id, |entry| entry.label.as_str());
    let mut text = format!("{} ({})\n", safe(label), safe(id));
    let fields = [
        ("Category", entry.map_or("", |entry| entry.category.as_str()).to_owned()),
        ("Lifecycle", entry.map_or("", |entry| entry.lifecycle.as_str()).to_owned()),
        ("Target", target.as_ref().map_or_else(String::new, |target| target.spec.clone())),
        ("Channel", target.as_ref().map_or_else(String::new, |target| target.channel.clone())),
        ("Installed", installed.as_ref().map_or_else(String::new, |value| value.version.clone())),
        ("Latest", latest),
        ("Path", installed.as_ref().and_then(|value| value.path.as_ref()).map_or_else(String::new, |path| path.display().to_string())),
        ("Commands", target.as_ref().map_or_else(String::new, |target| target.commands.join(", "))),
        ("Docs", entry.map_or("", |entry| entry.docs.as_str()).to_owned()),
        ("Status", check.map_or_else(String::new, |row| row.result.clone())),
        ("Notes", [entry.map_or("", |entry| entry.notes.as_str()), &channel_note,
            check.map_or("", |row| row.note.as_str())].into_iter().filter(|text| !text.is_empty()).collect::<Vec<_>>().join(" ")),
    ];
    for (key, value) in fields {
        let _ = writeln!(text, "{key}: {}", if value.is_empty() { "-".into() } else { safe(&value) });
    }
    output(&text)
}

fn safe(text: &str) -> String {
    crate::redact::sanitize_and_redact(text)
        .replace('\u{2014}', "-")
        .replace(" \u{2013} ", " - ")
}

async fn collect_inventory(ctx: &EngineContext) -> Result<detect::Inventory> {
    detect::collect_inventory(&ctx.provider_ctx, &ctx.catalog, &ctx.registry, ctx.provider_ctx.refresh).await
}

async fn inventory(ctx: &EngineContext, plain: bool) -> Result<()> {
    let inventory = collect_inventory(ctx).await?;
    if plain {
        output(&detect::format_inventory_plain(&inventory))
    } else {
        output(&(detect::format_inventory_json(&inventory)? + "\n"))
    }
}

async fn owners(ctx: &EngineContext, duplicates: bool) -> Result<()> {
    let inventory = collect_inventory(ctx).await?;
    let text = if duplicates {
        detect::format_duplicates_report(&inventory)
    } else {
        detect::format_owners_report(&inventory)
    };
    output(&text)
}

fn path_equal(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let norm = |path: &Path| {
            let text = path.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
            let trimmed = text.trim_end_matches('\\');
            if let Some(unc) = trimmed.strip_prefix(r"\\?\unc\") {
                format!(r"\\{unc}")
            } else {
                trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed).to_owned()
            }
        };
        norm(a) == norm(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn path_contains_dir(path_var: Option<&OsStr>, target: &Path) -> bool {
    let target_raw: PathBuf = target.components().collect();
    let target_canon = std::fs::canonicalize(target).ok();
    path_var
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| !dir.as_os_str().is_empty())
        .any(|dir| {
            let dir_raw: PathBuf = dir.components().collect();
            if path_equal(&dir_raw, &target_raw) {
                return true;
            }
            if let (Some(tc), Ok(dc)) = (&target_canon, std::fs::canonicalize(&dir)) {
                return path_equal(&dc, tc);
            }
            false
        })
}

async fn doctor_report(
    ctx: &EngineContext,
    details: bool,
) -> Result<(detect::DoctorReport, Vec<detect::PathShadow>)> {
    let (mut report, duplicates) = detect::run_doctor_with_duplicates(
        &ctx.provider_ctx, &ctx.catalog, &ctx.registry, details,
    ).await?;
    if ctx.paths.local_bin.is_dir() {
        let original = platform::original_path();
        let in_original = path_contains_dir(original.as_deref(), &ctx.paths.local_bin);
        let local_bin_display = safe(&ctx.paths.local_bin.display().to_string());
        let warning = format!("{local_bin_display} is outside PATH.");
        let matches_local_bin = |entry: &str| {
            entry.ends_with(" is outside PATH.") && entry.contains(&local_bin_display)
        };
        let has_warning = report.warnings.iter().any(|entry| matches_local_bin(entry));
        if !in_original && !has_warning {
            report.warnings.push(warning);
        } else if in_original && has_warning {
            report.warnings.retain(|entry| !matches_local_bin(entry));
        }
    }
    Ok((report, duplicates))
}

async fn doctor(ctx: &EngineContext, details: bool, fix: bool, sudo_setup: bool) -> Result<()> {
    if sudo_setup {
        return output(&detect::generate_sudoers_snippet(ctx.provider_ctx.platform));
    }
    let (result, duplicates) = doctor_report(ctx, details || fix).await?;
    output(&detect::format_doctor_report(&result, details || fix))?;
    if !fix {
        return Ok(());
    }
    if ctx.paths.local_bin.is_dir()
        && !path_contains_dir(platform::original_path().as_deref(), &ctx.paths.local_bin)
    {
        let local_bin = safe(&ctx.paths.local_bin.display().to_string());
        let (shell, quoted) = if cfg!(windows) {
            ("PowerShell", local_bin.replace('\'', "''"))
        } else {
            ("a POSIX shell", local_bin.replace('\'', "'\\''"))
        };
        output(&format!(
            "To add {local_bin} to PATH, run this in {shell}\naiup setup-path '{quoted}'\n"
        ))?;
    }
    let mut copies = BTreeSet::new();
    for duplicate in result.shadows.iter().chain(&duplicates) {
        let path = &duplicate.shadowed_path;
        if path.as_os_str().is_empty() || path == &duplicate.winner_path || !copies.insert(path) {
            continue;
        }
        output(&format!(
            "Check which copy of {} your shell uses before changing {} ({}).\n",
            safe(&duplicate.command), safe(&path.display().to_string()), safe(&duplicate.shadowed_owner),
        ))?;
    }
    Ok(())
}

async fn attention_text(ctx: &EngineContext) -> Result<(String, usize)> {
    let (result, _) = doctor_report(ctx, false).await?;
    let mut text = detect::format_doctor_report(&result, false);
    let unfinished = history::resume_targets(&ctx.paths)?;
    if !unfinished.is_empty() {
        let _ = writeln!(text, "\nUnfinished tools: {}", safe(&unfinished.join(", ")));
        text.push_str("Run aiup resume to continue.\n");
    }
    if !ctx.prefs.excluded.is_empty() || !ctx.prefs.holds.is_empty() {
        text.push('\n');
        text.push_str(&prefs::format_preferences(&ctx.prefs));
    }
    let warnings = result.warnings.len()
        + result.shadows.len()
        + result.missing_tools.len()
        + unfinished.len();
    Ok((text, warnings))
}

async fn attention(ctx: &EngineContext) -> Result<()> {
    output(&attention_text(ctx).await?.0)
}

async fn coverage(ctx: &EngineContext, all: bool, new_only: bool) -> Result<()> {
    let (diff, _, inventory) = engine::coverage_with_inventory(ctx, false).await?;
    let mut text = String::new();
    if diff.first {
        text.push_str("No saved inventory from an update run.\n");
    } else if let Some(since) = diff.since.as_deref() {
        let _ = writeln!(text, "Changes since {since}");
    }
    for (title, items) in [("New", &diff.new), ("Gone", &diff.gone)] {
        if new_only && title == "Gone" { break; }
        let _ = writeln!(text, "{title}: {}", items.len());
        for item in items {
            if let Some(id) = item.get("id").and_then(serde_json::Value::as_str) {
                let _ = writeln!(text, "  {}", safe(id));
            }
        }
    }
    if !new_only {
        let managed = inventory.items.iter().filter(|item| item.managed).count();
        let _ = writeln!(text, "Managed: {managed}\nDetected only: {}", inventory.items.len() - managed);
        for item in inventory.items.iter().filter(|item| all || !item.managed) {
            let _ = writeln!(text, "  {}  {}", safe(&item.id), safe(&item.owner));
        }
    }
    output(&text)
}

fn catalog_rows(ctx: &EngineContext, inventory: detect::Inventory) -> Vec<picker::CatalogItem> {
    let installed: BTreeMap<_, _> = inventory.items.iter()
        .filter_map(|item| item.catalog_id.as_deref().map(|id| (id, item))).collect();
    let platform = ctx.provider_ctx.platform;
    let mut rows = Vec::new();
    for entry in ctx.catalog.all_for_platform(platform) {
        let detected = installed.get(entry.id.as_str()).copied();
        let targets = channels::entry_targets(entry, platform);
        let channel = detected.map_or_else(|| {
            ctx.channels.picks.get(&entry.id).map(String::as_str)
                .or_else(|| targets.first().map(|target| target.channel.as_str()))
                .unwrap_or_else(|| catalog::loader::default_channel_for(entry, platform))
        }, |item| item.owner.as_str());
        let installable = !matches!(entry.lifecycle.as_str(), "archived" | "sunset")
            && targets.iter().any(|target| ctx.registry.get(&target.channel).is_some());
        let managed = detected.map_or(installable, |item| item.managed);
        let status = if detected.is_some() {
            if managed { "Installed" } else { "Detected only" }
        } else if installable {
            "Available to install"
        } else {
            "No install source"
        };
        rows.push(picker::CatalogItem {
            id: entry.id.clone(),
            label: safe(&entry.label),
            category: entry.category.clone(),
            lifecycle: entry.lifecycle.clone(),
            version: detected.map_or_else(String::new, |item| safe(&item.version)),
            channel: channel.into(),
            path: detected.and_then(|item| item.path.as_ref()).map_or_else(String::new, |path| safe(&path.display().to_string())),
            docs: entry.docs.clone(),
            status: ctx.prefs.policy_reason(&entry.id).unwrap_or_else(|| status.into()),
            notes: safe(&entry.notes),
            search_aliases: entry.aliases.iter().chain(&entry.commands).cloned().collect::<Vec<_>>().join(" "),
            installed: detected.is_some(),
            managed,
            installable,
            removable: detected.is_some() && managed && !matches!(entry.id.as_str(), "npm" | "brew"),
            ..picker::CatalogItem::default()
        });
    }
    for item in inventory.items.into_iter().filter(|item| item.catalog_id.is_none()) {
        let package = engine::plan::package_id(&item.id).is_some();
        let category = match item.owner.as_str() {
            "brew" if package => "homebrew/formulae".into(),
            "brew-cask" if package => "homebrew/casks".into(),
            manager if package => format!("packages/{manager}"),
            _ => "detected".into(),
        };
        let managed = package && item.managed && ctx.registry.get(&item.owner).is_some();
        rows.push(picker::CatalogItem {
            id: item.id,
            label: safe(&item.name),
            category,
            version: safe(&item.version),
            channel: item.owner,
            path: item.path.map_or_else(String::new, |path| safe(&path.display().to_string())),
            status: if managed { "Installed" } else { "Detected only" }.into(),
            search_aliases: item.commands.join(" "),
            installed: true,
            managed,
            removable: managed,
            ..picker::CatalogItem::default()
        });
    }
    rows
}

async fn browse(ctx: &mut EngineContext, flags: &Flags, mode: picker::Mode) -> Result<()> {
    let inventory = collect_inventory(ctx).await?;
    let items = catalog_rows(ctx, inventory);
    let mut categories = ctx.catalog.categories.clone();
    if ctx.provider_ctx.platform == PlatformKind::MacOs {
        for (id, name, emoji) in [
            ("homebrew/casks", "Homebrew apps", "🍺"),
            ("homebrew/formulae", "Homebrew formulae", "🍺"),
        ] {
            categories.push(crate::model::CategoryDef {
                id: id.into(), name: name.into(), emoji: emoji.into(),
                order: u32::MAX - 1, blurb: String::new(),
            });
        }
    }
    let options = picker::CatalogOptions {
        mode,
        view: match flags.list_view() {
            ListView::Overview => picker::View::Overview,
            ListView::All => picker::View::All,
            ListView::Installed => picker::View::Installed,
            ListView::Managed => picker::View::Managed,
            ListView::Detected => picker::View::Detected,
            ListView::Available => picker::View::Available,
        },
        sort_by_label: flags.list_sort() == ListSort::Label,
        category: flags.category.clone(),
        color: term::use_color(ctx.config.no_color),
        ascii: term::use_ascii(ctx.config.ascii),
    };
    if !tui::available(flags.plain) {
        output(&picker::render_plain(categories, items, options))?;
        return match mode {
            picker::Mode::Install => output("Run aiup install TOOL to choose an item.\n"),
            picker::Mode::Remove => output("Run aiup remove TOOL to choose an item.\n"),
            picker::Mode::Browse => Ok(()),
        };
    }
    let category_filter = flags.category.as_deref().filter(|cat| *cat != "updates");
    let check_for_view = mode == picker::Mode::Browse
        && !matches!(options.view, picker::View::Available | picker::View::Detected);
    let ids: Vec<_> = if check_for_view {
        items.iter().filter(|item| {
            item.installed
                && item.managed
                && category_filter.is_none_or(|filter| {
                    item.category == filter
                        || item
                            .category
                            .strip_prefix(filter)
                            .is_some_and(|suffix| suffix.starts_with('/'))
                })
                && engine::plan::package_id(&item.id).is_none_or(|(manager, _)| {
                    engine::plan::automatic_extras(manager)
                })
        }).map(|item| item.id.clone()).collect()
    } else {
        Vec::new()
    };
    let action = if ids.is_empty() {
        tui::run_terminal(move |interrupted| {
            picker::browse(categories, items, options, None, 0, interrupted)
        }).await?
    } else {
        let total_checks = ids.len();
        let (sender, receiver) = mpsc::channel();
        let mut view = std::pin::pin!(tui::run_terminal(move |interrupted| {
            picker::browse(categories, items, options, Some(receiver), total_checks, interrupted)
        }));
        let mut checking = std::pin::pin!(stream_catalog_updates(ctx.clone(), ids, sender));
        tokio::select! {
            result = &mut view => result,
            () = &mut checking => view.await,
        }?
    };
    match action {
        picker::CatalogAction::None => Ok(()),
        picker::CatalogAction::Install(tools) => update(ctx, flags, "install", tools, false, false).await,
        picker::CatalogAction::Update(tools) => update(ctx, flags, "only", tools, true, false).await,
        picker::CatalogAction::Remove(tools) => {
            if !flags.dry_run && !engine::confirm(&format!("Uninstall {}? [y/N] ", safe(&tools.join(", "))))? {
                return output("Uninstall cancelled.\n");
            }
            update(ctx, flags, "remove", tools, true, false).await
        }
    }
}

async fn stream_catalog_updates(mut ctx: EngineContext, tools: Vec<String>, sender: mpsc::Sender<picker::UpdateMessage>) {
    // Picker checks stream one completed tool at a time. Release note enrichment
    // is reserved for check/plan so these tasks do not share a writeback cache.
    std::sync::Arc::make_mut(&mut ctx.config).release_notes = false;
    ctx.provider_ctx.config = std::sync::Arc::clone(&ctx.config);
    let total = tools.len();
    let mut checked = 0usize;
    let mut tools = tools.into_iter();
    let mut pending = tokio::task::JoinSet::new();
    loop {
        for id in tools.by_ref().take(ctx.config.tui_prefetch_workers.saturating_sub(pending.len())) {
            let ctx = ctx.clone();
            pending.spawn(async move {
                engine::check::run_check_background(&ctx, &[id]).await
            });
        }
        match pending.join_next().await {
            Some(Ok(Ok(result))) => {
                checked = checked.saturating_add(1).min(total);
                for row in result.tools {
                    let update_available = row.result == "available";
                    let status = if row.note.is_empty() {
                        match row.result.as_str() {
                            "available" => "Update available".into(),
                            "unchanged" => "Up to date".into(),
                            _ => row.result,
                        }
                    } else {
                        row.note
                    };
                    if sender.send(picker::UpdateMessage::Tool {
                        id: row.tool, latest: row.latest, status, update_available,
                    }).is_err() {
                        return;
                    }
                }
                if sender.send(picker::UpdateMessage::Progress { checked, total }).is_err() {
                    return;
                }
            }
            Some(Ok(Err(error))) => {
                let _ = sender.send(picker::UpdateMessage::Unavailable(safe(&error.to_string())));
                return;
            }
            Some(Err(error)) => {
                let _ = sender.send(picker::UpdateMessage::Unavailable(format!("Update lookup stopped: {error}")));
                return;
            }
            None => break,
        }
    }
    let _ = sender.send(picker::UpdateMessage::Finished);
}

async fn channel_command(ctx: &EngineContext, policy: Option<&str>, tool: Option<&str>, channel: Option<&str>) -> Result<()> {
    if let Some(policy) = policy {
        if policy.is_empty() {
            return output(&format!("{}\n", ctx.channels.policy));
        }
        if !ctx.provider_ctx.dry_run {
            channels::write_channel(&ctx.paths, "*", policy)?;
        }
        return output(&format!("Channel policy: {policy}\n"));
    }
    let Some(tool) = tool else {
        let mut text = format!("Channel policy: {}\n", ctx.channels.policy);
        for entry in ctx.catalog.all_for_platform(ctx.provider_ctx.platform) {
            let targets = channels::entry_targets(entry, ctx.provider_ctx.platform);
            if targets.len() > 1 {
                let names: Vec<_> = targets.iter().map(|target| target.channel.as_str()).collect();
                let pick = ctx.channels.picks.get(&entry.id).map_or("default", String::as_str);
                let _ = writeln!(text, "{}  {}  ({pick})", entry.id, names.join(", "));
            }
        }
        return output(&text);
    };
    let entry = ctx.catalog.get(tool).ok_or_else(|| AiupError::Usage(format!("unknown tool '{tool}'")))?;
    let targets = channels::entry_targets(entry, ctx.provider_ctx.platform);
    if let Some(requested) = channel {
        if requested != "default" && !targets.iter().any(|target| target.channel == requested) {
            return Err(AiupError::Usage(format!("{} has no '{requested}' channel on this platform", entry.id)));
        }
        if !ctx.provider_ctx.dry_run {
            let choice = if requested == "default" { "" } else { requested };
            channels::write_channel(&ctx.paths, &entry.id, choice)?;
        }
        return output(&format!("{}: {requested}\n", entry.id));
    }
    let mut text = format!("{}\n", entry.label);
    let pick = ctx.channels.picks.get(&entry.id).map_or("default", String::as_str);
    let _ = writeln!(text, "Selected: {pick}");
    let mut tasks = tokio::task::JoinSet::new();
    for (index, target) in targets.iter().enumerate() {
        let Some(provider) = ctx.registry.get(&target.channel) else { continue };
        let provider_ctx = ctx.provider_ctx.clone();
        let target = target.clone();
        tasks.spawn(async move {
            let latest = provider
                .latest(&provider_ctx, &target)
                .await
                .ok()
                .flatten()
                .map(|value| safe(&value.version));
            (index, latest)
        });
    }
    let mut versions: Vec<Option<String>> = vec![None; targets.len()];
    while let Some(joined) = tasks.join_next().await {
        if let Ok((index, latest)) = joined {
            versions[index] = latest;
        }
    }
    for (target, latest) in targets.into_iter().zip(versions) {
        let _ = writeln!(text, "  {}  {}  {}", target.channel, target.spec, latest.as_deref().unwrap_or("-"));
    }
    output(&text)
}

async fn cleanup(ctx: &EngineContext, target: &str, apply: bool) -> Result<()> {
    if target == "history" {
        if apply {
            return Err(AiupError::Usage("cleanup history does not take --apply".into()));
        }
        return output(&history::cleanup_history(&ctx.paths)?);
    }
    output(&engine::cleanup::run_macos_cleanup(ctx, target, apply).await?)
}

async fn notify(ctx: &EngineContext, always: bool) -> Result<()> {
    let mut check_ctx = ctx.clone();
    std::sync::Arc::make_mut(&mut check_ctx.config).release_notes = false;
    check_ctx.provider_ctx.config = std::sync::Arc::clone(&check_ctx.config);
    let result = engine::run_check(&check_ctx, &[], true, false).await?;
    if result.interrupted {
        return Err(AiupError::Interrupted);
    }
    let tools: BTreeMap<_, _> = result.tools.iter()
        .filter(|row| row.result == "available")
        .map(|row| (row.tool.as_str(), row.latest.as_str())).collect();
    let system_count: usize = result.system_updates.iter().map(|row| row.count as usize).sum();
    let count = tools.len() + system_count;
    let remembered = ctx.paths.state_dir.join("notify-last.txt");
    if count == 0 {
        if result.tools.iter().any(|row| row.warning) {
            output("No verified updates are ready.\n")?;
        } else {
            output("Everything is up to date.\n")?;
        }
        if !ctx.provider_ctx.dry_run && remembered.is_file() {
            let _ = Paths::write_private_atomic(&remembered, b"");
        }
        return Ok(());
    }
    let title = format!("aiup: {count} {} ready", if count == 1 { "update" } else { "updates" });
    let names = tools.keys().take(3).copied().collect::<Vec<_>>();
    let mut body = names.join(", ");
    if tools.len() > names.len() {
        let _ = write!(body, " and {} more", tools.len() - names.len());
    }
    if system_count > 0 {
        if !body.is_empty() { body.push_str(". "); }
        let _ = write!(body, "{system_count} system updates");
    }
    body.push_str(". Run aiup to install updates.");
    let body = safe(&body);
    output(&format!("{title}. {body}\n"))?;
    if ctx.provider_ctx.dry_run {
        return Ok(());
    }
    let key = serde_json::to_vec(&(tools, &result.system_updates))?;
    if !always && prefs::read_bounded(&remembered).ok().flatten().as_ref() == Some(&key) {
        return Ok(());
    }
    if desktop_notification(&title, &body).await {
        let _ = Paths::write_private_atomic(&remembered, &key);
    } else {
        eprintln!("aiup: could not show a desktop notification");
    }
    Ok(())
}

async fn desktop_notification(title: &str, body: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        let script = "on run argv\ndisplay notification (item 2 of argv) with title (item 1 of argv)\nend run";
        notification_command("osascript", &["-e", script, "--", title, body]).await
    }
    #[cfg(target_os = "linux")]
    {
        if notification_command("notify-send", &["--", title, body]).await {
            return true;
        }
        let title = format!("{title:?}");
        let body = format!("{body:?}");
        notification_command("gdbus", &[
            "call", "--session", "--dest", "org.freedesktop.Notifications", "--object-path",
            "/org/freedesktop/Notifications", "--method", "org.freedesktop.Notifications.Notify",
            "aiup", "0", "", &title, &body, "[]", "{}", "5000",
        ]).await
    }
    #[cfg(windows)]
    {
        const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
[void][Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType=WindowsRuntime]
[void][Windows.UI.Notifications.ToastNotification, Windows.UI.Notifications, ContentType=WindowsRuntime]
[void][Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType=WindowsRuntime]
$title = [Security.SecurityElement]::Escape($env:AIUP_TOAST_TITLE)
$body = [Security.SecurityElement]::Escape($env:AIUP_TOAST_BODY)
$xml = [Windows.Data.Xml.Dom.XmlDocument]::new()
$xml.LoadXml("<toast><visual><binding template='ToastGeneric'><text>$title</text><text>$body</text></binding></visual></toast>")
$toast = [Windows.UI.Notifications.ToastNotification]::new($xml)
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Microsoft.Windows.PowerShell').Show($toast)
"#;
        let mut command = tokio::process::Command::new("powershell.exe");
        command.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", SCRIPT])
            .env("POWERSHELL_TELEMETRY_OPTOUT", "1")
            .env("AIUP_TOAST_TITLE", title)
            .env("AIUP_TOAST_BODY", body);
        notification_status(command).await
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (title, body);
        false
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn notification_command(program: &str, args: &[&str]) -> bool {
    let mut command = tokio::process::Command::new(program);
    command.args(args);
    notification_status(command).await
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
async fn notification_status(mut command: tokio::process::Command) -> bool {
    use std::process::Stdio;
    command.kill_on_drop(true).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    matches!(tokio::time::timeout(std::time::Duration::from_secs(5), command.status()).await,
        Ok(Ok(status)) if status.success())
}

fn read_events_sink(paths: &Paths, flags: &Flags, phase: &str) -> Result<fleet::EventSink> {
    let id = flags.run_id.clone().unwrap_or_else(crate::timeutil::new_uuid_v4);
    let mut sink = fleet::EventSink::new(paths, &id)?;
    sink.emit(fleet::FleetEvent::new("run_started"))?;
    let mut event = fleet::FleetEvent::new("phase");
    event.phase = Some(phase.into());
    sink.emit(event)?;
    Ok(sink)
}

fn finish_read_events(
    mut sink: fleet::EventSink,
    outcome: Result<(String, usize, usize)>,
    started: Instant,
) -> Result<()> {
    let mut summary = fleet::FleetEvent::new("summary");
    summary.elapsed_secs = Some(started.elapsed().as_secs());
    let exit = match &outcome {
        Ok((text, ready, warnings)) => {
            for line in text.lines().filter(|line| !line.is_empty()) {
                let mut event = fleet::FleetEvent::new("log");
                event.message = Some(line.to_owned());
                sink.emit(event)?;
            }
            summary.updated = Some(*ready);
            summary.warnings = Some(*warnings);
            0
        }
        Err(error) => {
            summary.failed = Some(usize::from(error.exit_code() != 130));
            summary.note = Some(error.to_string());
            error.exit_code()
        }
    };
    summary.exit_code = Some(exit);
    sink.emit(summary)?;
    sink.finish(exit)?;
    outcome.map(|_| ())
}

async fn readonly_events(ctx: &EngineContext, flags: &Flags, command: &Command) -> Result<()> {
    let phase = match command {
        Command::Doctor { .. } => "doctor",
        Command::Attention => "attention",
        Command::Plan { .. } => "plan",
        _ => "check",
    };
    let started = Instant::now();
    let sink = read_events_sink(&ctx.paths, flags, phase)?;
    let outcome = async {
        match command {
            Command::Doctor { details, .. } => {
                let (result, _) = doctor_report(ctx, *details).await?;
                let warnings = result.warnings.len() + result.shadows.len() + result.missing_tools.len();
                Ok((detect::format_doctor_report(&result, *details), 0, warnings))
            }
            Command::Attention => {
                let (text, warnings) = attention_text(ctx).await?;
                Ok((text, 0, warnings))
            }
            _ => {
                let (tools, plan, all) = match command {
                    Command::Check { tools } => (tools.as_slice(), false, false),
                    Command::Plan { all, tools } => (tools.as_slice(), true, *all),
                    Command::Group { command: GroupCommand::Check { name } } => {
                        let tools = ctx.prefs.groups.get(name).filter(|group| !group.is_empty())
                            .ok_or_else(|| AiupError::Usage(format!("group '{name}' is missing or empty")))?;
                        (tools.as_slice(), false, false)
                    }
                    _ => unreachable!("other commands use the update event stream"),
                };
                let result = engine::run_check(ctx, tools, plan || tools.is_empty(), plan).await?;
                if result.interrupted { return Err(AiupError::Interrupted); }
                let ready = result.tools.iter().filter(|row| matches!(row.result.as_str(), "available" | "planned")).count();
                let warnings = result.tools.iter().filter(|row| row.warning).count();
                Ok((report::render_check_table(&result, false, flags.show_unchanged || all), ready, warnings))
            }
        }
    }.await;
    finish_read_events(sink, outcome, started)
}

fn empty_update(flags: &Flags, mode: &str, ctx: &EngineContext) -> Result<()> {
    let note = "No unfinished or failed tools in saved runs.";
    if flags.events_jsonl {
        let sink = read_events_sink(&ctx.paths, flags, mode)?;
        return finish_read_events(sink, Ok((note.into(), 0, 0)), Instant::now());
    }
    let result = engine::RunReport {
        schema: report::RUN_SCHEMA.into(),
        mode: mode.into(),
        platform: ctx.provider_ctx.platform.to_string(),
        note: note.into(),
        ..engine::RunReport::default()
    };
    output(&report::render_run_json(&result)?)
}

async fn self_update(config: &Config, paths: &Paths, check: bool) -> Result<()> {
    output(&selfupdate::run_self_update(config, paths, check).await?)
}

async fn fleet_command(config: &Config, paths: &Paths, flags: &Flags, args: &FleetArgs) -> Result<()> {
    let default = FleetCommand::Update;
    let command = args.command.as_ref().unwrap_or(&default);
    let subcommand = match command {
        FleetCommand::List => {
            let hosts = fleet::list_hosts(config, paths)?;
            if flags.json {
                let payload = serde_json::json!({
                    "schema": "aiup-fleet-list-v1",
                    "hosts": hosts,
                });
                return output(&(serde_json::to_string_pretty(&payload)? + "\n"));
            }
            if hosts.is_empty() {
                return output("No saved fleet hosts.\n");
            }
            return output(&(hosts.join("\n") + "\n"));
        }
        FleetCommand::Add { hosts } | FleetCommand::Remove { hosts } => {
            let adding = matches!(command, FleetCommand::Add { .. });
            for host in hosts {
                if flags.dry_run {
                    output(&format!("Would {} {}\n", if adding { "add" } else { "remove" }, safe(host)))?;
                    continue;
                }
                let (changed, message, unchanged) = if adding {
                    (fleet::add_host(config, paths, host)?, "Added", "Already listed")
                } else {
                    (fleet::remove_host(config, paths, host)?, "Removed", "Not listed")
                };
                output(&format!("{} {}\n", if changed { message } else { unchanged }, safe(host)))?;
            }
            return Ok(());
        }
        FleetCommand::Discover => {
            let hosts = fleet::discover_tailscale_hosts(args.all_owners).await?;
            if flags.json {
                let mut added = Vec::new();
                if !flags.dry_run && args.add {
                    for host in &hosts {
                        if fleet::add_host(config, paths, host)? {
                            added.push(host.clone());
                        }
                    }
                }
                let payload = serde_json::json!({
                    "schema": "aiup-fleet-discover-v1",
                    "hosts": hosts,
                    "added": added,
                });
                return output(&(serde_json::to_string_pretty(&payload)? + "\n"));
            }
            if hosts.is_empty() {
                return output("No matching Tailscale hosts found.\n");
            }
            output(&(hosts.join("\n") + "\n"))?;
            if !flags.dry_run && (args.add || (term::is_tty_stdin() && term::is_tty_stderr()
                && engine::confirm("Add these hosts to the fleet list? [y/N] ")?))
            {
                for host in hosts {
                    if fleet::add_host(config, paths, &host)? {
                        output(&format!("Added {}\n", safe(&host)))?;
                    }
                }
            }
            return Ok(());
        }
        FleetCommand::Status => {
            let text = fleet::fleet_status(config, paths, &args.only, &args.exclude).await?;
            if flags.json {
                let rows: Vec<serde_json::Value> = text
                    .lines()
                    .filter_map(|line| {
                        let trimmed = line.trim();
                        if trimmed.is_empty() || trimmed == "No fleet hosts match the filters." {
                            return None;
                        }
                        let (host, status) = trimmed.split_once("  ")?;
                        Some(serde_json::json!({
                            "host": host.trim(),
                            "status": status.trim(),
                        }))
                    })
                    .collect();
                let payload = serde_json::json!({
                    "schema": "aiup-fleet-status-v1",
                    "hosts": rows,
                });
                return output(&(serde_json::to_string_pretty(&payload)? + "\n"));
            }
            return output(&text);
        }
        FleetCommand::Tail { host } => return finish(fleet::fleet_tail(config, paths, host).await?, "fleet tail"),
        FleetCommand::Update => "update",
        FleetCommand::Check => "check",
        FleetCommand::Plan => "plan",
        FleetCommand::Doctor => "doctor",
        FleetCommand::Attention => "attention",
        FleetCommand::Resume => "resume",
        FleetCommand::Retry => "retry",
        FleetCommand::Version => "version",
    };
    let dashboard = !flags.json && tui::available(flags.plain);
    let mut ctx = EngineContext::build(
        config.clone(), false, flags.no_sudo, flags.dry_run, flags.force, flags.refresh, true,
    )?;
    let mut passthrough_args = Vec::new();
    if flags.no_install {
        passthrough_args.push("--no-install".into());
    }
    if flags.timings {
        passthrough_args.push("--timings".into());
    }
    if let Some(seconds) = flags.heartbeat_seconds {
        passthrough_args.push(format!("--heartbeat-seconds={seconds}"));
    }
    let options = FleetOptions {
        subcommand: subcommand.into(),
        passthrough_args,
        only: args.only.clone(),
        exclude: args.exclude.clone(),
        dry_run: flags.dry_run,
        force: flags.force,
        show_unchanged: flags.show_unchanged,
        verbose: flags.verbose,
        refresh: flags.refresh,
        no_sudo: flags.no_sudo || config.no_sudo,
        plain: !dashboard && !flags.json,
        yes: false,
    };
    if flags.json {
        let (sender, receiver) = watch::channel(Vec::new());
        let code = fleet::run_fleet(&mut ctx, &options, Some(sender)).await?;
        let hosts = receiver.borrow();
        output(&fleet_drift_json(subcommand, flags.dry_run, code, paths, &hosts)?)?;
        return finish(code, "fleet run");
    }
    if !dashboard {
        return finish(fleet::run_fleet(&mut ctx, &options, None).await?, "fleet run");
    }

    let color = term::use_color(config.no_color);
    let ascii = term::use_ascii(config.ascii);
    let (sender, mut receiver) = watch::channel(Vec::new());
    let mut run = std::pin::pin!(fleet::run_fleet(&mut ctx, &options, Some(sender)));
    // The runner publishes its first host state after the upfront sudo prompt.
    tokio::select! {
        outcome = &mut run => {
            let code = outcome?;
            output(&fleet_summary(paths, &receiver.borrow()))?;
            return finish(code, "fleet run");
        }
        changed = receiver.changed() => {
            if changed.is_err() {
                let code = run.await?;
                output(&fleet_summary(paths, &receiver.borrow()))?;
                return finish(code, "fleet run");
            }
        }
    }
    let snapshot = receiver.clone();
    let mut dashboard = std::pin::pin!(tui::run_terminal(move |interrupted| {
        fleet_view::watch(receiver, color, ascii, interrupted)
    }));
    let (outcome, view) = tokio::select! {
        outcome = &mut run => (outcome, dashboard.await),
        view = &mut dashboard => {
            let exit = view?;
            if exit == fleet_view::DashboardExit::Quit {
                let hosts = snapshot.borrow().clone();
                let all_terminal = !hosts.is_empty()
                    && hosts.iter().all(|host| fleet_terminal_phase(host.phase));
                let local_active = hosts
                    .iter()
                    .any(|host| host.is_local && !fleet_terminal_phase(host.phase));
                if !all_terminal && !local_active {
                    output(&fleet_summary(paths, &hosts))?;
                    output("Fleet dashboard closed before all hosts finished. Remote runs may still be active. Run aiup fleet status to check progress.\n")?;
                    let any_failed = hosts.iter().any(|host| {
                        matches!(
                            host.phase,
                            fleet::FleetHostPhase::Failed | fleet::FleetHostPhase::CouldNotConnect
                        )
                    });
                    return Err(AiupError::Other(if any_failed {
                        "fleet run finished with errors before dashboard closed".into()
                    } else {
                        "fleet dashboard closed before all hosts finished".into()
                    }));
                }
                if local_active {
                    eprintln!("aiup: fleet dashboard closed; waiting for the active run to finish (Ctrl+C to stop)...");
                }
            }
            (run.await, Ok(exit))
        }
    };
    view?;
    let code = outcome?;
    let snapshot = snapshot.borrow();
    output(&fleet_summary(paths, &snapshot))?;
    finish(code, "fleet run")
}

fn fleet_terminal_phase(phase: fleet::FleetHostPhase) -> bool {
    matches!(
        phase,
        fleet::FleetHostPhase::Done
            | fleet::FleetHostPhase::Failed
            | fleet::FleetHostPhase::CouldNotConnect
            | fleet::FleetHostPhase::DisconnectedActive
    )
}

fn fleet_summary(paths: &Paths, hosts: &[fleet::FleetHostState]) -> String {
    use fleet::FleetHostPhase as Phase;
    let done = hosts.iter().filter(|host| host.phase == Phase::Done).count();
    let mut text = format!("Fleet summary: {done}/{} finished successfully\n", hosts.len());
    for host in hosts {
        let state = match host.phase {
            Phase::Connecting => "connecting",
            Phase::Running => "running",
            Phase::Waiting => "waiting",
            Phase::Reconnecting => "reconnecting",
            Phase::Done if host.reconnected => "reconnected, done",
            Phase::Done => "done",
            Phase::Failed => "failed",
            Phase::CouldNotConnect => "could not connect over SSH",
            Phase::DisconnectedActive => "disconnected while run was active",
        };
        let _ = write!(text, "  {}  {state}  {}:{:02}  {} updated, {} warnings, {} failed, {} deferred",
            safe(&host.host), host.elapsed_secs / 60, host.elapsed_secs % 60,
            host.updated, host.warnings, host.failed, host.deferred);
        if host.reboot_needed { text.push_str(", reboot needed"); }
        if host.deferred_reasons.iter().any(|reason| reason.to_ascii_lowercase().contains("sudo")) {
            text.push_str(", sudo password needed");
        }
        if host.is_local { text.push_str(" (this computer)"); }
        if !host.summary_note.is_empty() {
            let _ = write!(text, " ({})", safe(&host.summary_note));
        }
        text.push('\n');
    }
    let _ = writeln!(text, "Full output: {}", safe(&paths.fleet_dir.display().to_string()));
    text
}

fn fleet_drift_json(
    subcommand: &str,
    dry_run: bool,
    exit_code: i32,
    paths: &Paths,
    hosts: &[fleet::FleetHostState],
) -> Result<String> {
    use fleet::FleetHostPhase as Phase;

    let mut done = 0usize;
    let mut failed_hosts = 0usize;
    let mut unreachable = 0usize;
    let mut disconnected = 0usize;
    let mut updated = 0usize;
    let mut warnings = 0usize;
    let mut failed_tools = 0usize;
    let mut deferred = 0usize;
    let mut reboot_needed = 0usize;
    let mut drifted_hosts = 0usize;

    let host_rows: Vec<serde_json::Value> = hosts
        .iter()
        .map(|host| {
            let phase = match host.phase {
                Phase::Connecting => "connecting",
                Phase::Running => "running",
                Phase::Waiting => "waiting",
                Phase::Reconnecting => "reconnecting",
                Phase::Done => "done",
                Phase::Failed => "failed",
                Phase::CouldNotConnect => "could_not_connect",
                Phase::DisconnectedActive => "disconnected_active",
            };
            match host.phase {
                Phase::Done => done += 1,
                Phase::Failed => failed_hosts += 1,
                Phase::CouldNotConnect => unreachable += 1,
                Phase::DisconnectedActive => disconnected += 1,
                _ => {}
            }
            updated += host.updated;
            warnings += host.warnings;
            failed_tools += host.failed;
            deferred += host.deferred;
            if host.reboot_needed {
                reboot_needed += 1;
            }
            let drifted = host.phase != Phase::Done
                || host.updated > 0
                || host.warnings > 0
                || host.failed > 0
                || host.deferred > 0
                || host.reboot_needed
                || host.exit_code.is_some_and(|code| code != 0);
            if drifted {
                drifted_hosts += 1;
            }
            serde_json::json!({
                "host": safe(&host.host),
                "is_local": host.is_local,
                "run_id": host.run_id,
                "phase": phase,
                "drifted": drifted,
                "elapsed_secs": host.elapsed_secs,
                "updated": host.updated,
                "warnings": host.warnings,
                "failed": host.failed,
                "deferred": host.deferred,
                "reconnected": host.reconnected,
                "reboot_needed": host.reboot_needed,
                "deferred_reasons": host.deferred_reasons.iter().map(|reason| safe(reason)).collect::<Vec<_>>(),
                "summary_note": safe(&host.summary_note),
                "exit_code": host.exit_code,
            })
        })
        .collect();

    let payload = serde_json::json!({
        "schema": "aiup-fleet-v1",
        "command": subcommand,
        "dry_run": dry_run,
        "exit_code": exit_code,
        "fleet_dir": safe(&paths.fleet_dir.display().to_string()),
        "summary": {
            "total": hosts.len(),
            "done": done,
            "failed": failed_hosts,
            "could_not_connect": unreachable,
            "disconnected_active": disconnected,
            "updated": updated,
            "warnings": warnings,
            "failed_tools": failed_tools,
            "deferred": deferred,
            "reboot_needed": reboot_needed,
            "drifted_hosts": drifted_hosts,
            "has_drift": drifted_hosts > 0 || exit_code != 0,
        },
        "hosts": host_rows,
    });
    Ok(serde_json::to_string_pretty(&payload)? + "\n")
}
