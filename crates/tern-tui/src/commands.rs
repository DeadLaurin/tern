//! Slash-command registry and parser.
//!
//! [`BUILTIN_COMMANDS`] is the single source of truth for completion,
//! descriptions, and the interactive `/help` modal. Custom commands loaded from
//! `.tern/commands/` (and the global config directory) are expanded with
//! [`tern_context::SlashCommand::expand`] and submitted as prompts.
//!
//! Ported from Go's `internal/tui/commands.go`.

use tern_context::SlashCommand;

/// One built-in slash command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    /// Command name without the leading slash.
    pub name: &'static str,
    /// One-line description.
    pub description: &'static str,
    /// Usage string shown in `/help`.
    pub usage: &'static str,
    /// Whether the command accepts arguments.
    pub takes_args: bool,
}

/// Every built-in slash command, alphabetically sorted.
pub const BUILTIN_COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "accounts",
        description: "Manage multiple accounts and auto-failover",
        usage: "/accounts",
        takes_args: false,
    },
    CommandSpec {
        name: "agents",
        description: "Inspect sub-agents and their live transcripts",
        usage: "/agents [id]",
        takes_args: true,
    },
    CommandSpec {
        name: "attach",
        description: "Attach image files to the next prompt",
        usage: "/attach <path|clear>",
        takes_args: true,
    },
    CommandSpec {
        name: "balance",
        description: "Check remaining provider credit balance",
        usage: "/balance",
        takes_args: false,
    },
    CommandSpec {
        name: "cf",
        description: "Cloudflare Pages/Workers status and deploy",
        usage: "/cf [status|deploy]",
        takes_args: true,
    },
    CommandSpec {
        name: "changelog",
        description: "Show what's new in tern",
        usage: "/changelog",
        takes_args: false,
    },
    CommandSpec {
        name: "clear",
        description: "Clear the transcript view",
        usage: "/clear",
        takes_args: false,
    },
    CommandSpec {
        name: "compact",
        description: "Compact the conversation context",
        usage: "/compact [instructions]",
        takes_args: true,
    },
    CommandSpec {
        name: "config",
        description: "Show effective settings",
        usage: "/config",
        takes_args: false,
    },
    CommandSpec {
        name: "context",
        description: "Show context token usage",
        usage: "/context",
        takes_args: false,
    },
    CommandSpec {
        name: "copy",
        description: "Copy the last assistant response",
        usage: "/copy",
        takes_args: false,
    },
    CommandSpec {
        name: "cost",
        description: "Show session cost and cache stats",
        usage: "/cost",
        takes_args: false,
    },
    CommandSpec {
        name: "diff",
        description: "View a workspace diff in a scrollable pager",
        usage: "/diff [file]",
        takes_args: true,
    },
    CommandSpec {
        name: "effort",
        description: "Set reasoning effort immediately",
        usage: "/effort <none|low|high|max>",
        takes_args: true,
    },
    CommandSpec {
        name: "export",
        description: "Export the session transcript",
        usage: "/export [md|html] [path]",
        takes_args: true,
    },
    CommandSpec {
        name: "fork",
        description: "Fork the current session",
        usage: "/fork [name]",
        takes_args: true,
    },
    CommandSpec {
        name: "gh",
        description: "GitHub status, PRs, issues and releases",
        usage: "/gh [status|prs|issues|releases|pr <title>]",
        takes_args: true,
    },
    CommandSpec {
        name: "git",
        description: "Git diff, stage, commit and push",
        usage: "/git [status|diff|commit|push]",
        takes_args: true,
    },
    CommandSpec {
        name: "help",
        description: "Show commands and shortcuts",
        usage: "/help",
        takes_args: false,
    },
    CommandSpec {
        name: "jobs",
        description: "Inspect or kill background shell jobs",
        usage: "/jobs [kill <id>]",
        takes_args: true,
    },
    CommandSpec {
        name: "logout",
        description: "Log out of a provider and choose another",
        usage: "/logout [provider]",
        takes_args: true,
    },
    CommandSpec {
        name: "mcp",
        description: "Inspect MCP servers",
        usage: "/mcp",
        takes_args: false,
    },
    CommandSpec {
        name: "memory",
        description: "Manage persistent project and global memories",
        usage: "/memory [list|show <name>|add <name> <text>|rm <name>]",
        takes_args: true,
    },
    CommandSpec {
        name: "mode",
        description: "Set the permission mode",
        usage: "/mode <ask|auto-edit|yolo|plan>",
        takes_args: true,
    },
    CommandSpec {
        name: "model",
        description: "Switch model and reasoning effort",
        usage: "/model [name]",
        takes_args: true,
    },
    CommandSpec {
        name: "mouse",
        description: "Toggle TUI mouse capture",
        usage: "/mouse",
        takes_args: false,
    },
    CommandSpec {
        name: "name",
        description: "Rename the current session",
        usage: "/name <name>",
        takes_args: true,
    },
    CommandSpec {
        name: "plan",
        description: "Toggle read-only plan mode",
        usage: "/plan",
        takes_args: false,
    },
    CommandSpec {
        name: "plugins",
        description: "Browse plugins, sandbox, LSP, MCP servers and skills",
        usage: "/plugins",
        takes_args: false,
    },
    CommandSpec {
        name: "provider",
        description: "Configure or switch AI provider",
        usage: "/provider",
        takes_args: false,
    },
    CommandSpec {
        name: "queue",
        description: "Queue a prompt, or inspect/clear queued prompts",
        usage: "/queue [text|clear|run]",
        takes_args: true,
    },
    CommandSpec {
        name: "quit",
        description: "Exit tern",
        usage: "/quit",
        takes_args: false,
    },
    CommandSpec {
        name: "rewind",
        description: "Rewind edits to an earlier turn",
        usage: "/rewind [turn]",
        takes_args: true,
    },
    CommandSpec {
        name: "sessions",
        description: "Browse and resume sessions",
        usage: "/sessions [query]",
        takes_args: true,
    },
    CommandSpec {
        name: "setup",
        description: "Configure a provider and API key",
        usage: "/setup",
        takes_args: false,
    },
    CommandSpec {
        name: "skills",
        description: "Browse and load skills",
        usage: "/skills [name]",
        takes_args: true,
    },
    CommandSpec {
        name: "stats",
        description: "Usage and cache dashboard",
        usage: "/stats",
        takes_args: false,
    },
    CommandSpec {
        name: "steer",
        description: "Steer the active turn mid-flight",
        usage: "/steer <text>",
        takes_args: true,
    },
    CommandSpec {
        name: "steps",
        description: "View or set the max tool steps per turn",
        usage: "/steps [n]",
        takes_args: true,
    },
    CommandSpec {
        name: "theme",
        description: "Switch the color theme",
        usage: "/theme [dark|light]",
        takes_args: true,
    },
    CommandSpec {
        name: "thinking",
        description: "Set reasoning effort or visibility",
        usage: "/thinking <none|low|high|max>",
        takes_args: true,
    },
    CommandSpec {
        name: "tools",
        description: "Toggle tool display (compact/expanded/hidden)",
        usage: "/tools [compact|expanded|hidden]",
        takes_args: true,
    },
    CommandSpec {
        name: "undo",
        description: "Undo the latest edit turn",
        usage: "/undo",
        takes_args: false,
    },
    CommandSpec {
        name: "version",
        description: "Show version and update status",
        usage: "/version",
        takes_args: false,
    },
    CommandSpec {
        name: "yolo",
        description: "Toggle allow-all permission mode",
        usage: "/yolo",
        takes_args: false,
    },
];

/// Finds a built-in command spec by name (case-insensitive).
pub fn find_spec(name: &str) -> Option<&'static CommandSpec> {
    let name = name.trim().trim_start_matches('/');
    BUILTIN_COMMANDS
        .iter()
        .find(|spec| spec.name.eq_ignore_ascii_case(name))
}

/// Completion candidates for a partial command (with or without a leading `/`).
pub fn complete(prefix: &str) -> Vec<&'static CommandSpec> {
    let prefix = prefix.trim().trim_start_matches('/').to_ascii_lowercase();
    let mut out: Vec<&'static CommandSpec> = BUILTIN_COMMANDS
        .iter()
        .filter(|spec| spec.name.starts_with(&prefix))
        .collect();
    out.sort_by_key(|spec| spec.name);
    out
}

/// A canonical parsed slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `/help`
    Help,
    /// `/accounts`
    Accounts,
    /// `/logout [provider]`
    Logout(String),
    /// `/model [name]`
    Model(String),
    /// `/provider`
    Provider,
    /// `/effort <level>` and `/thinking <level>`
    Effort(String),
    /// `/attach <path|clear>`
    Attach(String),
    /// `/diff [file]`
    Diff(String),
    /// `/jobs [kill <id>]`
    Jobs(String),
    /// `/memory [list|show <name>|add <name> <text>|rm <name>]`
    Memory(String),
    /// `/super-yolo` (hidden; not listed in [`BUILTIN_COMMANDS`])
    SuperYolo,
    /// `/mode <mode>`
    Mode(String),
    /// `/yolo`
    Yolo,
    /// `/plan`
    Plan,
    /// `/clear`
    Clear,
    /// `/compact [instructions]`
    Compact(String),
    /// `/sessions [query]`
    Sessions(String),
    /// `/fork [name]`
    Fork(String),
    /// `/name <name>`
    Name(String),
    /// `/rewind [turn]`
    Rewind(String),
    /// `/export [format] [path]`
    Export(String),
    /// `/git [subcommand]`
    Git(String),
    /// `/gh [status|prs|issues|releases|pr <title>]` and `/github`
    GitHub(String),
    /// `/cf [status|deploy]` and `/cloudflare`
    Cloudflare(String),
    /// `/agents [id]`
    Agents(String),
    /// `/mcp`
    Mcp,
    /// `/skills [name]`
    Skills(String),
    /// `/queue [clear|run]`
    Queue(String),
    /// `/cost`
    Cost,
    /// `/context`
    Context,
    /// `/stats`
    Stats,
    /// `/config`
    Config,
    /// `/tools [mode]`
    Tools(String),
    /// `/theme [dark|light]`
    Theme(String),
    /// `/setup`
    Setup,
    /// `/steps [n]`
    Steps(String),
    /// `/steer <text>`
    Steer(String),
    /// `/copy`
    Copy,
    /// `/undo`
    Undo,
    /// `/balance`
    Balance,
    /// `/changelog`
    Changelog,
    /// `/version`
    Version,
    /// `/plugins`
    Plugins,
    /// `/mouse`
    Mouse,
    /// `/quit`
    Quit,
}

impl Command {
    /// The command name without a slash.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Help => "help",
            Self::Accounts => "accounts",
            Self::Logout(_) => "logout",
            Self::Attach(_) => "attach",
            Self::Diff(_) => "diff",
            Self::Jobs(_) => "jobs",
            Self::Memory(_) => "memory",
            Self::SuperYolo => "super-yolo",
            Self::Model(_) => "model",
            Self::Provider => "provider",
            Self::Effort(_) => "effort",
            Self::Mode(_) => "mode",
            Self::Yolo => "yolo",
            Self::Plan => "plan",
            Self::Clear => "clear",
            Self::Compact(_) => "compact",
            Self::Sessions(_) => "sessions",
            Self::Fork(_) => "fork",
            Self::Name(_) => "name",
            Self::Rewind(_) => "rewind",
            Self::Export(_) => "export",
            Self::Git(_) => "git",
            Self::GitHub(_) => "gh",
            Self::Cloudflare(_) => "cf",
            Self::Agents(_) => "agents",
            Self::Mcp => "mcp",
            Self::Skills(_) => "skills",
            Self::Queue(_) => "queue",
            Self::Cost => "cost",
            Self::Context => "context",
            Self::Stats => "stats",
            Self::Config => "config",
            Self::Tools(_) => "tools",
            Self::Theme(_) => "theme",
            Self::Setup => "setup",
            Self::Steps(_) => "steps",
            Self::Steer(_) => "steer",
            Self::Copy => "copy",
            Self::Undo => "undo",
            Self::Balance => "balance",
            Self::Changelog => "changelog",
            Self::Version => "version",
            Self::Plugins => "plugins",
            Self::Mouse => "mouse",
            Self::Quit => "quit",
        }
    }

    /// The raw argument string, if the command takes arguments.
    pub fn args(&self) -> &str {
        match self {
            Self::Logout(args) => args,
            Self::Attach(args)
            | Self::Diff(args)
            | Self::Jobs(args)
            | Self::Memory(args)
            | Self::Model(args)
            | Self::Effort(args)
            | Self::Mode(args)
            | Self::Compact(args)
            | Self::Sessions(args)
            | Self::Fork(args)
            | Self::Name(args)
            | Self::Rewind(args)
            | Self::Export(args)
            | Self::Git(args)
            | Self::GitHub(args)
            | Self::Cloudflare(args)
            | Self::Agents(args)
            | Self::Skills(args)
            | Self::Queue(args)
            | Self::Tools(args)
            | Self::Theme(args)
            | Self::Steps(args)
            | Self::Steer(args) => args,
            _ => "",
        }
    }

    /// Parses a canonical command name and its arguments.
    pub fn from_name(name: &str, args: &str) -> Option<Self> {
        let args = args.trim().to_string();
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "help" => Self::Help,
            "accounts" | "account" => Self::Accounts,
            "logout" | "signout" => Self::Logout(args),
            "attach" => Self::Attach(args),
            "diff" => Self::Diff(args),
            "jobs" | "job" => Self::Jobs(args),
            "memory" | "memories" => Self::Memory(args),
            "super-yolo" | "superyolo" => Self::SuperYolo,
            "model" | "models" => Self::Model(args),
            "provider" | "providers" => Self::Provider,
            "effort" | "thinking" => Self::Effort(args),
            "mode" => Self::Mode(args),
            "yolo" => Self::Yolo,
            "plan" => Self::Plan,
            "clear" => Self::Clear,
            "compact" => Self::Compact(args),
            "sessions" => Self::Sessions(args),
            "fork" => Self::Fork(args),
            "name" => Self::Name(args),
            "rewind" => Self::Rewind(args),
            "export" => Self::Export(args),
            "git" => Self::Git(args),
            "gh" | "github" => Self::GitHub(args),
            "cf" | "cloudflare" => Self::Cloudflare(args),
            "agents" => Self::Agents(args),
            "mcp" => Self::Mcp,
            "skills" => Self::Skills(args),
            "queue" => Self::Queue(args),
            "cost" => Self::Cost,
            "context" => Self::Context,
            "stats" => Self::Stats,
            "config" => Self::Config,
            "tools" => Self::Tools(args),
            "theme" => Self::Theme(args),
            "setup" => Self::Setup,
            "steps" | "max-steps" | "maxsteps" => Self::Steps(args),
            "steer" => Self::Steer(args),
            "copy" => Self::Copy,
            "undo" => Self::Undo,
            "balance" => Self::Balance,
            "changelog" | "whatsnew" => Self::Changelog,
            "version" => Self::Version,
            "plugins" | "plugin" => Self::Plugins,
            "mouse" => Self::Mouse,
            "quit" | "exit" => Self::Quit,
            _ => return None,
        })
    }
}

/// The outcome of parsing one input line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    /// A built-in command.
    Builtin(Command),
    /// A custom prompt command, already expanded with its arguments.
    Custom {
        /// The loaded command.
        command: SlashCommand,
        /// Prompt after placeholder expansion.
        expanded: String,
    },
    /// An unrecognized command name.
    Unknown {
        /// The unknown name.
        name: String,
    },
}

/// Slash-command parse failures.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommandError {
    /// The input contained no command name.
    #[error("empty command. Type /help for available commands.")]
    Empty,
    /// A custom command expanded to an empty prompt.
    #[error("custom command /{0} expanded to an empty prompt")]
    EmptyExpansion(String),
}

/// Parses a slash command line, resolving custom commands.
pub fn parse(line: &str, custom: &[SlashCommand]) -> Result<Parsed, CommandError> {
    let body = line.trim();
    let body = body.strip_prefix('/').unwrap_or(body).trim();
    if body.is_empty() {
        return Err(CommandError::Empty);
    }
    let (name, args) = match body.split_once(char::is_whitespace) {
        Some((name, args)) => (name.trim(), args.trim()),
        None => (body, ""),
    };
    if name.is_empty() {
        return Err(CommandError::Empty);
    }
    if let Some(command) = Command::from_name(name, args) {
        return Ok(Parsed::Builtin(command));
    }
    if let Some(command) = custom
        .iter()
        .find(|command| command.name.eq_ignore_ascii_case(name))
    {
        let expanded = command.expand(args);
        if expanded.trim().is_empty() {
            return Err(CommandError::EmptyExpansion(command.name.clone()));
        }
        return Ok(Parsed::Custom {
            command: command.clone(),
            expanded,
        });
    }
    Ok(Parsed::Unknown {
        name: name.to_string(),
    })
}

/// One row in the `/help` modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpItem {
    /// Command name without a slash.
    pub name: String,
    /// Usage string.
    pub usage: String,
    /// Description.
    pub detail: String,
    /// Whether selecting the row should pre-fill arguments.
    pub takes_args: bool,
}

/// Builds the `/help` rows, including custom commands.
pub fn help_items(custom: &[SlashCommand]) -> Vec<HelpItem> {
    let mut items: Vec<HelpItem> = BUILTIN_COMMANDS
        .iter()
        .map(|spec| HelpItem {
            name: spec.name.to_string(),
            usage: spec.usage.to_string(),
            detail: spec.description.to_string(),
            takes_args: spec.takes_args,
        })
        .collect();
    for command in custom {
        items.push(HelpItem {
            name: command.name.clone(),
            usage: format!("/{}", command.name),
            detail: if command.description.is_empty() {
                command.path.display().to_string()
            } else {
                command.description.clone()
            },
            takes_args: true,
        });
    }
    items.sort_by(|left, right| left.name.cmp(&right.name));
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn custom(name: &str, template: &str) -> SlashCommand {
        SlashCommand {
            name: name.to_string(),
            description: "custom".to_string(),
            path: format!("/tmp/{name}.md").into(),
            scope: tern_context::Scope::Project,
            template: template.to_string(),
        }
    }

    #[test]
    fn registry_is_sorted_and_complete() {
        let mut names: Vec<&str> = BUILTIN_COMMANDS.iter().map(|spec| spec.name).collect();
        let original = names.clone();
        names.sort_unstable();
        assert_eq!(names, original);
        for required in [
            "help", "model", "effort", "mode", "yolo", "plan", "clear", "compact", "sessions",
            "fork", "rewind", "export", "git", "gh", "cf", "agents", "mcp", "skills", "queue",
            "cost", "theme", "setup", "plugins", "quit", "attach", "diff", "jobs", "memory",
            "accounts", "logout",
        ] {
            assert!(find_spec(required).is_some(), "missing {required}");
        }
        // The hidden super-yolo command stays out of the registry, `/help`
        // and completion.
        assert!(find_spec("super-yolo").is_none());
        assert!(complete("/super").is_empty());
    }

    #[test]
    fn parses_hidden_super_yolo_and_new_commands() {
        assert_eq!(
            parse("/super-yolo", &[]).unwrap(),
            Parsed::Builtin(Command::SuperYolo)
        );
        assert_eq!(
            parse("/superyolo", &[]).unwrap(),
            Parsed::Builtin(Command::SuperYolo)
        );
        assert_eq!(
            parse("/attach shot.png", &[]).unwrap(),
            Parsed::Builtin(Command::Attach("shot.png".into()))
        );
        assert_eq!(
            parse("/memory add notes hello", &[]).unwrap(),
            Parsed::Builtin(Command::Memory("add notes hello".into()))
        );
        assert_eq!(
            parse("/jobs kill job-1", &[]).unwrap(),
            Parsed::Builtin(Command::Jobs("kill job-1".into()))
        );
        assert_eq!(
            parse("/diff src/a.rs", &[]).unwrap(),
            Parsed::Builtin(Command::Diff("src/a.rs".into()))
        );
    }

    #[test]
    fn parses_commands_and_aliases() {
        assert_eq!(
            parse("/accounts", &[]).unwrap(),
            Parsed::Builtin(Command::Accounts)
        );
        assert_eq!(
            parse("/logout openrouter", &[]).unwrap(),
            Parsed::Builtin(Command::Logout("openrouter".into()))
        );
        assert_eq!(
            parse("/logout", &[]).unwrap(),
            Parsed::Builtin(Command::Logout(String::new()))
        );
        assert_eq!(
            parse("/model gpt-5", &[]).unwrap(),
            Parsed::Builtin(Command::Model("gpt-5".into()))
        );
        assert_eq!(
            parse("/thinking max", &[]).unwrap(),
            Parsed::Builtin(Command::Effort("max".into()))
        );
        assert_eq!(
            parse("/maxsteps 12", &[]).unwrap(),
            Parsed::Builtin(Command::Steps("12".into()))
        );
        assert_eq!(
            parse("/plugins", &[]).unwrap(),
            Parsed::Builtin(Command::Plugins)
        );
        assert!(matches!(
            parse("/ext", &[]).unwrap(),
            Parsed::Unknown { .. }
        ));
        assert_eq!(
            parse("/gh prs", &[]).unwrap(),
            Parsed::Builtin(Command::GitHub("prs".into()))
        );
        assert_eq!(
            parse("/github status", &[]).unwrap(),
            Parsed::Builtin(Command::GitHub("status".into()))
        );
        assert_eq!(
            parse("/gh pr Add the sidebar", &[]).unwrap(),
            Parsed::Builtin(Command::GitHub("pr Add the sidebar".into()))
        );
        assert_eq!(
            parse("/cf deploy", &[]).unwrap(),
            Parsed::Builtin(Command::Cloudflare("deploy".into()))
        );
        assert_eq!(
            parse("/cloudflare", &[]).unwrap(),
            Parsed::Builtin(Command::Cloudflare(String::new()))
        );
        assert_eq!(parse("/help", &[]).unwrap(), Parsed::Builtin(Command::Help));
        assert_eq!(parse("  ", &[]), Err(CommandError::Empty));
    }

    #[test]
    fn unknown_commands_are_reported() {
        assert_eq!(
            parse("/nope x", &[]).unwrap(),
            Parsed::Unknown {
                name: "nope".into()
            }
        );
    }

    #[test]
    fn custom_commands_expand_arguments() {
        let commands = vec![custom("review", "Review $ARGUMENTS then $1")];
        let parsed = parse("/review file.rs", &commands).unwrap();
        match parsed {
            Parsed::Custom { expanded, .. } => assert_eq!(expanded, "Review file.rs then file.rs"),
            other => panic!("unexpected: {other:?}"),
        }
        let empty = vec![custom("blank", "   ")];
        assert_eq!(
            parse("/blank", &empty),
            Err(CommandError::EmptyExpansion("blank".into()))
        );
    }

    #[test]
    fn completion_matches_prefixes() {
        let matches: Vec<&str> = complete("/se").iter().map(|spec| spec.name).collect();
        assert_eq!(matches, vec!["sessions", "setup"]);
        assert_eq!(complete("/").len(), BUILTIN_COMMANDS.len());
        assert!(complete("/zzz").is_empty());
    }

    #[test]
    fn help_items_include_custom_commands() {
        let items = help_items(&[custom("review", "x")]);
        assert!(items.iter().any(|item| item.name == "review"));
        assert!(items.iter().any(|item| item.name == "model"));
        assert!(items.iter().any(|item| item.name == "gh"));
        assert!(items.iter().any(|item| item.name == "cf"));
        assert!(items.iter().any(|item| item.name == "plugins"));
        let model = items.iter().find(|item| item.name == "model").unwrap();
        assert!(model.takes_args);
        assert_eq!(model.usage, "/model [name]");
    }
}
