//! Keep terminal drawing independent of gateway I/O.
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Intro,
    Discover,
    Send(String),
    Slash(String),
    Cancel,
    New,
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestKind {
    Approval { allow_once: bool, allow_deny: bool },
    Clarification,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRequest {
    pub id: String,
    pub generation: u64,
    pub title: String,
    pub details: String,
    pub kind: RequestKind,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Intro(crate::banner::Info),
    Reset,
    Commands(Vec<SlashCommand>),
    Session(String),
    Delta(String),
    Busy(bool),
    Requests(Vec<PendingRequest>),
    Done,
    Error(String),
    Status(String),
    Notice(String),
    Draft(String),
    History { user: bool, text: String },
}

pub struct Ui {
    pub profile: String,
    pub session: Option<String>,
    pub commands: UnboundedSender<Command>,
    pub events: UnboundedReceiver<Event>,
}

pub struct Backend {
    pub interactive: bool,
    pub commands: UnboundedReceiver<Command>,
    pub events: UnboundedSender<Event>,
}

pub fn pair(profile: String, session: Option<String>) -> (Ui, Backend) {
    let (commands, input) = unbounded_channel();
    let (events, output) = unbounded_channel();
    (
        Ui {
            profile,
            session,
            commands,
            events: output,
        },
        Backend {
            interactive: false,
            commands: input,
            events,
        },
    )
}

pub fn during_turn(text: &str) -> bool {
    matches!(
        text.split_whitespace().next(),
        Some(
            "/btw"
                | "/queue"
                | "/q"
                | "/steer"
                | "/s"
                | "/goal"
                | "/subgoal"
                | "/loop"
                | "/approve"
                | "/deny"
        )
    )
}

impl Command {
    // Only interactive input may invoke commands. Files, pipes and -q are data.
    pub fn interactive(text: String) -> Self {
        if text.trim_start().starts_with('/') {
            Self::Slash(text.trim().to_owned())
        } else {
            Self::Send(text)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
}

pub fn local_commands() -> Vec<SlashCommand> {
    [
        ("/rewind", "List prompts or rewind to edit prompt N"),
        ("/retry", "Retry the last text turn"),
        (
            "/init",
            "Ask Mercury to create or update project instructions",
        ),
        ("/plan", "Ask Mercury for an implementation plan"),
        ("/review", "Review the work just discussed"),
        (
            "/rollback",
            "List workspace checkpoints or preview a restore",
        ),
        ("/update", "Exit and update the terminal"),
        ("/image", "Attach an image or clear staged images"),
        ("/btw", "Ask a side question outside conversation history"),
        (
            "/diff",
            "Show Git changes, optionally staged, all or --stat",
        ),
        ("/worktree", "List worktrees or preview pruning"),
        (
            "/insights",
            "Count sessions and messages over a time window",
        ),
        ("/debug", "Show local diagnostics without log text"),
        ("/curator", "Show, pause or resume skill maintenance"),
        ("/redraw", "Redraw the terminal"),
        ("/palette", "Open the command palette"),
        ("/footer", "Show or hide the footer"),
        ("/timestamps", "Show or hide timestamps"),
        ("/ts", "Show or hide timestamps"),
        ("/statusbar", "Control the status bar"),
        ("/sb", "Control the status bar"),
        ("/skin", "List or select colors"),
        ("/verbose", "Change tool detail"),
        ("/copy", "Copy an assistant reply"),
        ("/sessions", "List conversations"),
        ("/resume", "List chats or resume by title or ID"),
        ("/branch", "Branch this conversation"),
        ("/fork", "Branch this conversation"),
        ("/undo", "Remove the last N turns"),
        ("/save", "Save a redacted conversation"),
        ("/reload", "Refresh skills"),
        ("/agents", "List active terminal tasks"),
        ("/history", "Show conversation history"),
        ("/skills", "List installed skills"),
        ("/plugins", "List installed plugins"),
        ("/mcp", "List MCP servers"),
        ("/profile", "List profiles"),
        ("/memory", "Show profile memory notes"),
        ("/help", "Show terminal help"),
        ("/commands", "List gateway commands"),
        ("/new", "Start a new conversation"),
        ("/reset", "Start a new conversation"),
        ("/clear", "Clear the screen and start a new conversation"),
        ("/status", "Show the current session"),
        ("/session", "Show the current session"),
        ("/cancel", "Interrupt the current turn"),
        ("/stop", "Interrupt the current turn"),
        ("/quit", "Exit Mercury"),
        ("/exit", "Exit Mercury"),
    ]
    .into_iter()
    .map(|(name, description)| SlashCommand {
        name: name.into(),
        description: description.into(),
    })
    .collect()
}

pub fn catalog(manifest: &serde_json::Value) -> Vec<SlashCommand> {
    let mut commands = local_commands();
    if let Some(names) = manifest["canon"].as_object() {
        for (name, canonical) in names {
            let Some(key) = canonical.as_str() else {
                continue;
            };
            if !name.starts_with('/')
                || name.chars().any(char::is_control)
                || commands.iter().any(|c| c.name == *name)
            {
                continue;
            }
            let description = manifest["commands"][key]["description"]
                .as_str()
                .unwrap_or_default();
            commands.push(SlashCommand {
                name: name.clone(),
                description: description.chars().filter(|c| !c.is_control()).collect(),
            });
        }
    }
    commands.sort_by(|a, b| a.name.cmp(&b.name));
    commands
}

/// One terminal help row: the usage column and its description.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelpRow {
    pub usage: String,
    pub description: String,
}

fn printable(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect()
}

fn usage(name: &str, hint: &str) -> String {
    if hint.is_empty() {
        printable(name)
    } else {
        format!("{} {}", printable(name), printable(hint))
    }
}

/// Help rows for every canonical command in a gateway command manifest.
pub fn help_rows(manifest: &serde_json::Value) -> Vec<HelpRow> {
    let mut rows: Vec<HelpRow> = manifest["commands"]
        .as_object()
        .map(|commands| {
            commands
                .iter()
                .map(|(name, entry)| HelpRow {
                    usage: usage(name, entry["args_hint"].as_str().unwrap_or_default()),
                    description: printable(entry["description"].as_str().unwrap_or_default()),
                })
                .collect()
        })
        .unwrap_or_default();
    if rows.is_empty() {
        return finish_help(
            local_commands()
                .into_iter()
                .map(|row| HelpRow {
                    usage: row.name,
                    description: row.description,
                })
                .collect(),
        );
    }
    // Terminal-only commands (clear, redraw, redraw-only flags) never reach the
    // gateway registry, so the manifest alone would hide them.
    let known: std::collections::HashSet<&str> = manifest["canon"]
        .as_object()
        .map(|canon| canon.keys().map(String::as_str).collect())
        .unwrap_or_default();
    rows.extend(
        local_commands()
            .into_iter()
            .filter(|row| !known.contains(row.name.as_str()))
            .map(|row| HelpRow {
                usage: row.name,
                description: row.description,
            }),
    );
    finish_help(rows)
}

fn finish_help(mut rows: Vec<HelpRow>) -> Vec<HelpRow> {
    rows.sort_by(|left, right| left.usage.cmp(&right.usage));
    rows
}

/// One help row for a resolved `/help <command>` reply.
pub fn resolved_help_row(result: &serde_json::Value) -> Option<HelpRow> {
    let name = result["name"]
        .as_str()
        .or_else(|| result["canonical"].as_str())?;
    Some(HelpRow {
        usage: usage(name, result["args_hint"].as_str().unwrap_or_default()),
        description: printable(result["description"].as_str().unwrap_or_default()),
    })
}

/// Render help rows inside `width` columns. Wrapping happens on word
/// boundaries, so a narrow terminal never splits a word or overruns its edge.
pub fn help_text(rows: &[HelpRow], width: usize) -> String {
    let width = width.max(20);
    let widest = rows.iter().map(|row| row.usage.width()).max().unwrap_or(0);
    // A single `/help <command>` row keeps its full usage; a full list caps the
    // usage column so descriptions still fit.
    let column = if rows.len() == 1 {
        widest
    } else {
        widest.min(34)
    };
    let inline = width >= column + 20;
    let mut lines = Vec::new();
    for row in rows {
        if !inline {
            lines.push(clip_line(&row.usage, width));
            for part in wrap_words(&row.description, width.saturating_sub(2)) {
                lines.push(format!("  {part}"));
            }
            continue;
        }
        let indent = column + 2;
        let mut parts = wrap_words(&row.description, width.saturating_sub(indent)).into_iter();
        let first = parts.next().unwrap_or_default();
        lines.push(format!(
            "{:<column$}  {}",
            clip_line(&row.usage, column),
            first
        ));
        for part in parts {
            lines.push(format!("{}{part}", " ".repeat(indent)));
        }
    }
    lines.join("\n")
}

/// Split text into lines no wider than `width`, breaking between words and
/// inside a word only when that word cannot fit on a line by itself.
pub fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if word.width() > width {
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            let mut piece = String::new();
            let mut cells = 0;
            for part in word.graphemes(true) {
                let size = part.width();
                if cells + size > width && !piece.is_empty() {
                    lines.push(std::mem::take(&mut piece));
                    cells = 0;
                }
                piece.push_str(part);
                cells += size;
            }
            line = piece;
            continue;
        }
        if !line.is_empty() {
            if line.width() + 1 + word.width() > width {
                lines.push(std::mem::take(&mut line));
            } else {
                line.push(' ');
            }
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn clip_line(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let mut used = 0;
    let mut out = String::new();
    for part in text.graphemes(true) {
        let size = part.width();
        if used + size > width.saturating_sub(1) {
            out.push('…');
            break;
        }
        used += size;
        out.push_str(part);
    }
    out
}

#[test]
fn gateway_aliases_and_local_actions_are_safe() {
    let rows = catalog(
        &serde_json::json!({"canon":{"/m":"/model","/quit":"/model","/bad\n":"/model"},"commands":{"/model":{"description":"Model\u{1b}"}}}),
    );
    assert_eq!(
        rows.iter().find(|c| c.name == "/m").unwrap().description,
        "Model"
    );
    assert_eq!(rows.iter().filter(|c| c.name == "/quit").count(), 1);
    assert!(!rows.iter().any(|c| c.name.contains('\n')));
    assert_eq!(
        Command::interactive(" /m".into()),
        Command::Slash("/m".into())
    );
}

#[test]
fn a_single_help_row_keeps_its_whole_usage() {
    let rows = vec![HelpRow {
        usage: "/model [model] [--provider <provider>]".into(),
        description: "Show or select the model".into(),
    }];
    let text = help_text(&rows, 80);
    assert!(
        text.starts_with("/model [model] [--provider <provider>]"),
        "{text}"
    );
}

#[test]
fn help_rows_wrap_inside_the_terminal_width() {
    let rows = vec![
        HelpRow {
            usage: "/worktree".into(),
            description: "List worktrees or preview pruning".into(),
        },
        HelpRow {
            usage: "/subgoal".into(),
            description: "Add or remove acceptance criteria on the active goal".into(),
        },
    ];
    let narrow = help_text(&rows, 40);
    for line in narrow.lines() {
        assert!(line.width() <= 40, "overlong help line {line:?}");
    }
    assert!(narrow.contains("pruning"), "{narrow}");
    assert!(!narrow.contains("prun\ning"), "{narrow}");
    let wide = help_text(&rows, 100);
    assert!(
        wide.lines()
            .any(|line| line.starts_with("/worktree") && line.ends_with("pruning")),
        "{wide}"
    );
    assert!(wide.lines().all(|line| line.width() <= 100), "{wide}");
}

#[test]
fn help_rows_carry_usage_and_strip_control_characters() {
    let manifest = serde_json::json!({
        "canon": {"/model": "/model"},
        "commands": {
            "/model": {"description": "Show or select the model",
                       "args_hint": "[model] [--provider <provider>]"},
            "/bad\u{1}": {"description": "Control\u{7} characters"}
        }
    });
    let rows = help_rows(&manifest);
    let bad = rows.iter().find(|row| row.usage == "/bad").unwrap();
    assert_eq!(bad.description, "Control characters");
    let model = rows
        .iter()
        .find(|row| row.usage.starts_with("/model"))
        .unwrap();
    assert_eq!(model.usage, "/model [model] [--provider <provider>]");
    assert_eq!(
        rows.iter()
            .filter(|row| row.usage == "/model [model] [--provider <provider>]")
            .count(),
        1
    );
    // Terminal-only commands stay listed even though the gateway never sees them.
    assert!(rows.iter().any(|row| row.usage == "/redraw"));
    assert!(rows.iter().any(|row| row.usage == "/footer"));
    let mut names: Vec<&str> = rows.iter().map(|row| row.usage.as_str()).collect();
    names.sort_unstable();
    let unique = names.len();
    names.dedup();
    assert_eq!(names.len(), unique, "help rows must not repeat a command");
    let resolved = resolved_help_row(&serde_json::json!({
        "name": "/cron add", "args_hint": "<schedule> -- <prompt>",
        "description": "Add a scheduled routine"
    }))
    .unwrap();
    assert_eq!(resolved.usage, "/cron add <schedule> -- <prompt>");
}

#[test]
fn wrapping_never_splits_a_word_that_fits_a_line() {
    let lines = wrap_words("alpha beta gamma delta", 11);
    assert_eq!(
        lines,
        vec!["alpha beta".to_owned(), "gamma delta".to_owned()]
    );
    let long = wrap_words("abcdefghijk", 5);
    assert_eq!(
        long,
        vec!["abcdefgh".to_owned(), "ijk".to_owned()],
        "widths below eight clamp to eight columns"
    );
}
