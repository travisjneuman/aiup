//! Command-line grammar and process-wide options.

mod commands;

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};

use crate::error::{AiupError, Result};
use crate::model::PlatformKind;

pub use commands::run;

#[derive(Debug, Parser)]
#[command(
    name = "aiup",
    about = "Update installed AI tools, browse the catalog, and run updates across your fleet.",
    args_override_self = true
)]
pub struct Cli {
    #[command(flatten)]
    pub(crate) flags: Flags,
    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

#[derive(Debug, Args)]
pub(crate) struct Flags {
    /// Show actions without running them.
    #[arg(long, global = true)]
    pub dry_run: bool,
    /// Print results as JSON.
    #[arg(long, global = true)]
    pub json: bool,
    /// Include updater output and additional details.
    #[arg(long, global = true)]
    pub verbose: bool,
    /// Include unchanged tools in the report.
    #[arg(long, global = true)]
    pub show_unchanged: bool,
    /// Run updates even when versions appear current.
    #[arg(long, global = true)]
    pub force: bool,
    /// Leave missing tools uninstalled.
    #[arg(long, global = true)]
    pub no_install: bool,
    /// Print a plain report without colors or a picker.
    #[arg(long, global = true)]
    pub plain: bool,
    /// Refresh local inventory and release data.
    #[arg(long, global = true)]
    pub refresh: bool,
    /// Show command timing.
    #[arg(long, global = true)]
    pub timings: bool,
    /// Set the interval between run heartbeats.
    #[arg(long, global = true, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    pub heartbeat_seconds: Option<u64>,
    /// Filter the catalog by category.
    #[arg(long, global = true, value_name = "CAT")]
    pub category: Option<String>,
    /// Choose which catalog rows to show (default: overview).
    #[arg(long, global = true, value_enum)]
    pub view: Option<ListView>,
    /// Sort tools by ID or label (default: id).
    #[arg(long, global = true, value_enum)]
    pub sort: Option<ListSort>,
    /// Limit catalog output to a platform.
    #[arg(long, global = true, value_enum)]
    pub platform: Option<PlatformFilter>,
    /// Skip the upfront sudo prompt.
    #[arg(long, global = true)]
    pub no_sudo: bool,
    /// Stream run events as JSONL.
    #[arg(long, global = true, conflicts_with = "json")]
    pub events_jsonl: bool,
    /// Set the persistent run ID.
    #[arg(long, global = true, value_name = "UUID", value_parser = parse_run_id)]
    pub run_id: Option<String>,
}

impl Flags {
    pub fn list_view(&self) -> ListView {
        self.view.unwrap_or(ListView::Overview)
    }

    pub fn list_sort(&self) -> ListSort {
        self.sort.unwrap_or(ListSort::Id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ListView {
    Overview,
    All,
    Installed,
    Managed,
    Detected,
    Available,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ListSort {
    Id,
    Label,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum PlatformFilter {
    All,
    #[value(name = "macos", aliases = ["darwin", "osx"])]
    MacOs,
    Linux,
    #[value(aliases = ["win", "win32"])]
    Windows,
}

impl PlatformFilter {
    pub fn platform(self) -> Option<PlatformKind> {
        match self {
            Self::All => None,
            Self::MacOs => Some(PlatformKind::MacOs),
            Self::Linux => Some(PlatformKind::Linux),
            Self::Windows => Some(PlatformKind::Windows),
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Update installed tools.
    #[command(visible_aliases = ["full", "core"])]
    Update,
    /// Update or install the named tools.
    Only { #[arg(required = true)] tools: Vec<String> },
    /// Update npm and its managed tools.
    NpmUpdate,
    /// Resume unfinished work from a saved run.
    Resume,
    /// Retry failed tools from a saved run.
    Retry,
    /// Browse the tool catalog.
    List { #[arg(long)] detected: bool },
    /// Look up available updates.
    Check { tools: Vec<String> },
    /// Show planned updates.
    Plan { #[arg(long)] all: bool, tools: Vec<String> },
    /// Install tools from the catalog.
    Install { tools: Vec<String> },
    /// Remove installed tools.
    #[command(visible_alias = "uninstall")]
    Remove { tools: Vec<String> },
    /// Show items that need attention.
    Attention,
    /// Show which managers own installed tools.
    Owners,
    /// Show tools with more than one installed copy.
    Duplicates,
    /// List saved runs.
    History {
        tool: Option<String>,
        /// Show only the newest matching run.
        #[arg(long)]
        latest: bool,
    },
    /// Read saved run output.
    Logs { tool: Option<String> },
    /// Explain how aiup manages a tool.
    Explain { tool: String },
    /// Show a tool's catalog preview.
    Preview { tool: String },
    /// Open official documentation for a tool.
    #[command(visible_aliases = ["home", "open"])]
    Docs { #[arg(short, long)] print: bool, tool: String },
    /// Find installation and PATH conflicts.
    Doctor {
        #[arg(long)] details: bool,
        #[arg(long)] fix: bool,
        #[arg(long)] sudo_setup: bool,
    },
    /// Show managed coverage and detected tools.
    Coverage {
        #[arg(long)] all: bool,
        #[arg(long)] new: bool,
    },
    /// Show how to get started.
    Welcome,
    /// Show exclusions, holds, and named groups.
    Preferences,
    /// Exclude a tool from updates.
    Exclude { tool: String },
    /// Include a tool in updates again.
    Include { tool: String },
    /// Hold a tool through the given date.
    Hold { tool: String, #[arg(value_name = "YYYY-MM-DD")] date: String },
    /// End a tool's hold.
    Unhold { tool: String },
    /// Save, run, or check a named group.
    Group { #[command(subcommand)] command: GroupCommand },
    /// Show or change update settings.
    Settings { #[command(subcommand)] command: Option<Setting> },
    /// Show or choose installation channels.
    Channel {
        #[arg(long, num_args = 0..=1, default_missing_value = "", conflicts_with_all = ["tool", "channel"])]
        policy: Option<String>,
        tool: Option<String>,
        channel: Option<String>,
    },
    /// Run the system update lane.
    System { #[arg(long)] yes: bool },
    /// Export the current tools and preferences.
    Export { file: Option<PathBuf> },
    /// Review and import a saved tool list.
    Import { file: PathBuf },
    /// Send a desktop notification for available updates.
    Notify { #[arg(long)] always: bool },
    /// Review leftover apps, packages, or run history.
    Cleanup { target: String, #[arg(long)] apply: bool },
    /// Show locally detected tools and packages.
    Inventory,
    /// Export the catalog definition.
    Catalog {
        #[arg(long, visible_alias = "md", conflicts_with_all = ["contracts", "sync_docs", "json"])]
        markdown: bool,
        #[arg(long, conflicts_with_all = ["sync_docs", "json"])]
        contracts: bool,
        #[arg(long, conflicts_with = "json")]
        sync_docs: bool,
    },
    /// Read npm dependencies declared in a project's package.json.
    Project { dir: PathBuf },
    /// List or manage local recipes.
    Recipe { #[command(subcommand)] command: Option<RecipeCommand> },
    /// Run aiup across your fleet and follow saved runs.
    Fleet(FleetArgs),
    /// Read events from a persistent run.
    Attach {
        #[arg(value_name = "RUN_ID")]
        id: String,
        #[arg(long, default_value_t = 0)]
        from_seq: u64,
        #[arg(long)]
        wait: bool,
    },
    /// Check or install a signed aiup update.
    SelfUpdate { #[arg(long)] check: bool },
    /// Add directories to your user PATH.
    SetupPath { #[arg(required = true)] dirs: Vec<PathBuf> },
    /// Print the aiup version.
    Version,
}

#[derive(Debug, Subcommand)]
pub(crate) enum GroupCommand {
    Set { name: String, #[arg(required = true)] tools: Vec<String> },
    Run { name: String },
    Check { name: String },
    Remove { name: String },
}

#[derive(Debug, Subcommand)]
pub(crate) enum Setting {
    Cleanup { value: String },
    System { value: String },
    Mas { value: String },
    Aur { value: String },
    Recipes { value: String },
    Extras { manager: Option<String>, #[arg(requires = "manager")] value: Option<String> },
    Sudo { value: Option<String> },
    /// Update TOOL with your own program at PATH, or `off` to use aiup's updater again.
    Updater { #[arg(requires = "path")] tool: Option<String>, path: Option<String> },
}

#[derive(Debug, Subcommand)]
pub(crate) enum RecipeCommand {
    List,
    Add { id: String },
    Approve { id: Option<String> },
    Path,
}

#[derive(Debug, Args)]
pub(crate) struct FleetArgs {
    /// Run only on these comma-separated hosts.
    #[arg(long, global = true, value_delimiter = ',')]
    pub only: Vec<String>,
    /// Skip these comma-separated hosts.
    #[arg(long, global = true, value_delimiter = ',')]
    pub exclude: Vec<String>,
    /// Add discovered hosts to the fleet list.
    #[arg(long, global = true)]
    pub add: bool,
    /// Include shared and tagged hosts during discovery.
    #[arg(long, global = true)]
    pub all_owners: bool,
    #[command(subcommand)]
    pub command: Option<FleetCommand>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum FleetCommand {
    Update,
    Check,
    Plan,
    Doctor,
    Attention,
    Resume,
    Retry,
    Version,
    List,
    Add { #[arg(required = true)] hosts: Vec<String> },
    Remove { #[arg(required = true)] hosts: Vec<String> },
    Discover,
    Status,
    Tail { host: String },
}

impl Cli {
    pub fn parse_env() -> Result<Option<Self>> {
        let (args, first_command) = normalize_argv(std::env::args_os());
        let cli = match Self::try_parse_from(args) {
            Ok(cli) => cli,
            Err(error) if error.kind() == ErrorKind::DisplayHelp => {
                error.print()?;
                return Ok(None);
            }
            Err(error) => {
                if matches!(error.kind(), ErrorKind::InvalidSubcommand | ErrorKind::UnknownArgument) {
                    if let Some(word) = first_command.as_deref() {
                        if !word.starts_with('-') && word != "help"
                            && !Self::command().get_subcommands().any(|subcommand| {
                                subcommand.get_name() == word
                                    || subcommand.get_all_aliases().any(|alias| alias == word)
                            })
                        {
                            return Err(AiupError::Usage(format!("unknown command '{word}'")));
                        }
                    }
                }
                return Err(parse_error(&error));
            }
        };
        cli.validate()?;
        Ok(Some(cli))
    }

    pub fn allows_root(&self) -> bool {
        matches!(self.command, Some(Command::Version | Command::Catalog { .. }))
    }

    fn validate(&self) -> Result<()> {
        let json_allowed = matches!(
            self.command,
            None | Some(
                Command::Update | Command::Only { .. } | Command::NpmUpdate | Command::Resume
                | Command::Retry | Command::Check { .. } | Command::Plan { .. }
                | Command::System { .. } | Command::Inventory | Command::Catalog { .. }
                | Command::Group { command: GroupCommand::Run { .. } | GroupCommand::Check { .. } }
                | Command::Fleet(FleetArgs {
                    command: None | Some(
                        FleetCommand::Update | FleetCommand::Check | FleetCommand::Plan
                        | FleetCommand::Doctor | FleetCommand::Attention | FleetCommand::Resume
                        | FleetCommand::Retry | FleetCommand::Version | FleetCommand::List
                        | FleetCommand::Discover | FleetCommand::Status
                    ),
                    ..
                })
            )
        );
        let events_allowed = json_allowed && !matches!(
            self.command,
            Some(Command::Catalog { .. } | Command::Inventory | Command::Fleet(_))
        )
            || matches!(self.command, Some(Command::Version | Command::Attention
                | Command::Doctor { fix: false, sudo_setup: false, .. }));
        if self.flags.events_jsonl && !events_allowed {
            return Err(AiupError::Usage("--events-jsonl works with fleet run commands".into()));
        }
        if self.flags.json && !json_allowed {
            return Err(AiupError::Usage(
                "--json works with update runs, check, plan, system, inventory, catalog, and fleet".into(),
            ));
        }
        if self.flags.json && self.flags.plain && matches!(self.command, Some(Command::Inventory)) {
            return Err(AiupError::Usage("pick one of --json or --plain".into()));
        }
        let is_picker = match &self.command {
            Some(Command::List { detected: false }) => true,
            Some(Command::Install { tools } | Command::Remove { tools }) => tools.is_empty(),
            _ => false,
        };
        if self.flags.category.is_some() && !is_picker {
            return Err(AiupError::Usage(
                "--category works with list, install, and remove when browsing the catalog".into(),
            ));
        }
        if self.flags.view.is_some() && !is_picker {
            return Err(AiupError::Usage(
                "--view works with list, install, and remove when browsing the catalog".into(),
            ));
        }
        if self.flags.sort.is_some() && !is_picker {
            return Err(AiupError::Usage(
                "--sort works with list, install, and remove when browsing the catalog".into(),
            ));
        }
        if let Some(view) = self.flags.view {
            match &self.command {
                Some(Command::Install { tools })
                    if tools.is_empty()
                        && matches!(view, ListView::Installed | ListView::Managed | ListView::Detected) =>
                {
                    return Err(AiupError::Usage(
                        "--view for install must be overview, all, or available".into(),
                    ));
                }
                Some(Command::Remove { tools })
                    if tools.is_empty() && matches!(view, ListView::Detected | ListView::Available) =>
                {
                    return Err(AiupError::Usage(
                        "--view for remove must be overview, all, installed, or managed".into(),
                    ));
                }
                _ => (),
            }
        }
        if self.flags.platform.is_some()
            && !matches!(
                self.command,
                Some(Command::Catalog {
                    contracts: false,
                    sync_docs: false,
                    ..
                })
            )
        {
            return Err(AiupError::Usage(
                "--platform works with catalog export (JSON or --markdown)".into(),
            ));
        }
        if let Some(Command::Fleet(args)) = &self.command {
            if (args.add || args.all_owners) && !matches!(args.command, Some(FleetCommand::Discover)) {
                return Err(AiupError::Usage("--add and --all-owners are for fleet discover".into()));
            }
            if (!args.only.is_empty() || !args.exclude.is_empty())
                && matches!(
                    args.command,
                    Some(
                        FleetCommand::List
                            | FleetCommand::Add { .. }
                            | FleetCommand::Remove { .. }
                            | FleetCommand::Discover
                            | FleetCommand::Tail { .. }
                    )
                )
            {
                return Err(AiupError::Usage(
                    "--only and --exclude work with fleet runs and fleet status".into(),
                ));
            }
        }
        Ok(())
    }
}

fn parse_run_id(value: &str) -> std::result::Result<String, String> {
    let bytes = value.as_bytes();
    if bytes.len() == 36 && bytes.iter().enumerate().all(|(index, byte)| {
        if matches!(index, 8 | 13 | 18 | 23) { *byte == b'-' } else { byte.is_ascii_hexdigit() }
    }) {
        Ok(value.to_owned())
    } else {
        Err("expected a UUID".into())
    }
}

// Move global options ahead of the subcommand so their ordering, including
// repeated options and options between nested command words, stays predictable.
fn normalize_argv(args: impl IntoIterator<Item = OsString>) -> (Vec<OsString>, Option<String>) {
    let mut args = args.into_iter();
    let mut globals = vec![args.next().unwrap_or_else(|| OsString::from("aiup"))];
    let mut command = Vec::new();
    while let Some(arg) = args.next() {
        if arg == OsStr::new("--") {
            command.push(arg);
            command.extend(args);
            break;
        }
        let raw = arg.to_str().unwrap_or_default();
        let (flag, inline_value) = raw.split_once('=').unwrap_or((raw, ""));
        match flag {
            "--heartbeat-seconds" | "--category" | "--view" | "--sort" | "--platform" | "--run-id" => {
                let separate_value = inline_value.is_empty() && !raw.ends_with('=');
                globals.push(arg);
                if separate_value {
                    globals.extend(args.next());
                }
            }
            "--dry-run" | "--json" | "--verbose" | "--show-unchanged" | "--force" | "--no-install"
            | "--plain" | "--refresh" | "--timings" | "--no-sudo" | "--events-jsonl" => globals.push(arg),
            "--version" | "-V" if command.is_empty() && raw == flag => command.push("version".into()),
            _ => command.push(arg),
        }
    }
    let first_command = command.first().and_then(|arg| arg.to_str()).map(str::to_owned);
    globals.extend(command);
    (globals, first_command)
}

fn parse_error(error: &clap::Error) -> AiupError {
    let invalid = |kind| match error.get(kind) {
        Some(ContextValue::String(value)) => Some(value.as_str()),
        _ => None,
    };
    let message = match error.kind() {
        ErrorKind::InvalidSubcommand => invalid(ContextKind::InvalidSubcommand)
            .map(|word| format!("unknown command '{word}'")),
        ErrorKind::UnknownArgument => invalid(ContextKind::InvalidArg).map(|word| {
            if word.starts_with('-') {
                format!("unknown option '{word}'")
            } else {
                format!("unexpected argument '{word}'")
            }
        }),
        _ => None,
    };
    AiupError::Usage(message.unwrap_or_else(|| {
        let rendered = error.to_string();
        rendered.lines().find_map(|line| line.strip_prefix("error: "))
            .unwrap_or("invalid arguments").trim_end_matches('.').to_owned()
    }))
}
