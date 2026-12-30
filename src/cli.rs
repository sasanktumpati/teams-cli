use crate::completions;
use crate::daemon;
use crate::doctor;
use crate::formatters::{self as fmt, Quoted};
use crate::identity;
use crate::ingest::{indexeddb::TeamsCache, sync};
use crate::json_codec;
use crate::launchd;
use crate::live::clients::{ams, sharepoint};
use crate::live::compose::{self, BodyFormat, Importance};
use crate::live::error::LiveError;
use crate::live::fetch;
use crate::live::policy::{self, Principal, Scope};
use crate::live::service::backfill::{BackfillRequest, DEFAULT_BACKFILL_MAX_PAGES, DEFAULT_BACKFILL_PAGE_SIZE};
use crate::live::service::chats::{ChatStateRequest, CreateChatRequest, MemberChangeRequest, RenameChatRequest};
use crate::live::service::messages::{
    DeleteDraftRequest, DraftRequest, EditMessageRequest, FileUpload, ForwardMessageRequest, MediaUpload,
    MessageActionRequest, ReactMessageRequest, ReminderRequest, SendMessageRequest,
};
use crate::live::service::{ArchiveSource, LiveService};
use crate::live::session;
use crate::paths;
use crate::query::resolve::{self, Strictness};
use crate::query::{api, export, views};
use crate::repl;
use crate::skill;
use crate::storage::{archive, backups, migrations};
use crate::timeutil::{iso, short};
use crate::update;
use crate::watch;
use clap::{Args, CommandFactory, Parser, Subcommand};
use serde_json::{Value, json};
use std::fs;
use std::io::Read;
use std::path::PathBuf;

pub const VERSION: &str = crate::VERSION;
pub const MIN_SYNC_INTERVAL: u64 = 10;

#[derive(Args, Debug, Clone)]
pub struct TimeRangeArgs {
    #[arg(
        long,
        alias = "after",
        help = "Only items at or after this time (e.g. 7d, today, 2026-11-01)"
    )]
    pub since: Option<String>,
    #[arg(long, alias = "before", help = "Only items before this time")]
    pub until: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct WriteConfirmArgs {
    #[arg(long, help = "Preview the request without executing")]
    pub dry_run: bool,
    #[arg(long, help = "Execute the live action (also requires TEAMS_CLI_ENABLE_WRITES=1)")]
    pub yes: bool,
    #[arg(long, help = "Output as JSON")]
    pub json: bool,
}

impl WriteConfirmArgs {
    fn is_dry_run(&self) -> bool {
        self.dry_run || !self.yes
    }
}

#[derive(Args, Debug, Clone)]
pub struct ReplArgs {
    #[arg(
        value_name = "CODE_OR_FILE",
        help = "Inline JavaScript code or path to a .js file (reads stdin if omitted)"
    )]
    pub code: Option<String>,
    #[arg(
        short = 'e',
        long = "eval",
        value_name = "CODE",
        help = "Inline JavaScript code to evaluate"
    )]
    pub eval: Option<String>,
    #[arg(
        short = 'f',
        long = "file",
        value_name = "FILE",
        value_hint = clap::ValueHint::FilePath,
        help = "JavaScript file to evaluate"
    )]
    pub file: Option<PathBuf>,
    #[arg(
        long,
        value_name = "NAME",
        help = "Persistent session name (default: $TEAMS_CLI_REPL_SESSION or \"default\")"
    )]
    pub session: Option<String>,
    #[arg(
        long,
        help = "Run in a one-shot isolated scope without reading or writing session state"
    )]
    pub fresh: bool,
    #[arg(long, help = "Clear saved session variables, functions, and $outN (keeps state)")]
    pub reset: bool,
    #[arg(
        long,
        default_value = "30s",
        value_name = "DUR",
        help = "Script timeout (e.g. 30s, 2m, 500ms; max 5m)"
    )]
    pub timeout: String,
    #[arg(
        short = 'o',
        long,
        alias = "output",
        value_name = "PATH",
        value_hint = clap::ValueHint::FilePath,
        help = "Write full un-spilled return value to a .json or .csv file"
    )]
    pub out: Option<PathBuf>,
    #[arg(long, help = "Disable auto-spilling large outputs to $outN")]
    pub full: bool,
    #[arg(long, help = "Print the TypeScript API & object definitions (repl.d.ts) and exit")]
    pub types: bool,
    #[arg(long, help = "Preview all live writes inside REPL without executing")]
    pub dry_run: bool,
    #[arg(
        long,
        help = "Allow high-impact live writes inside REPL (still requires TEAMS_CLI_ENABLE_WRITES=1)"
    )]
    pub yes: bool,
    #[arg(long, help = "Omit <teams-data> wrapper tags around output")]
    pub raw: bool,
    #[arg(long, help = "Output structured JSON envelope")]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct SearchArgs {
    #[arg(help = "Search words, \"exact phrase\", OR, NOT, or -exclude (optional when filters are set)")]
    pub query: Vec<String>,
    #[arg(long, help = "Limit to one chat (name fragment or id)")]
    pub chat: Option<String>,
    #[arg(
        long,
        help = "Rank by BM25 relevance (subject weighted higher) instead of newest first"
    )]
    pub relevance: bool,
    #[arg(
        long,
        alias = "include-history",
        help = "Also match wording later edited out of messages"
    )]
    pub history: bool,
    #[arg(long, help = "Return only the match count")]
    pub count: bool,
    #[arg(long, help = "Only messages that have at least one file, image, or link attachment")]
    pub has_attachments: bool,
    #[command(flatten)]
    pub time: TimeRangeArgs,
    #[arg(long = "from", alias = "sender", help = "Limit to one sender (name, email, or id)")]
    pub sender: Option<String>,
    #[arg(
        long,
        short = 'n',
        default_value_t = 30,
        value_parser = nonneg_int,
        allow_negative_numbers = true,
        help = "Maximum results to return (0 = all)"
    )]
    pub limit: usize,
    #[arg(long, help = "Print full message text instead of truncated snippets")]
    pub full: bool,
    #[arg(long, help = "Abbreviate long URLs and attachment links in text output")]
    pub compact: bool,
    #[arg(long, help = "Sync from Teams cache before searching")]
    pub sync: bool,
    #[arg(long, alias = "include-events", help = "Include system events")]
    pub events: bool,
    #[arg(long, help = "Output as JSON")]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct LightWriteArgs {
    #[arg(long, help = "Preview the request without executing")]
    pub dry_run: bool,
    #[arg(long, help = "Output as JSON")]
    pub json: bool,
}

#[derive(Parser)]
#[command(
    name = "teams",
    display_name = "teams-cli",
    version = VERSION,
    about = "Durable local archive, QuickJS code mode (`teams repl`), OpenAPI HTTP API, and CLI for Microsoft Teams.",
    after_help = "Agents: skip if the teams-cli skill is already in your context; otherwise run `teams --skill` (or `teams skill install --auto`). Prefer `teams repl` for multi-step queries; run `teams docs` for every command and flag on one page."
)]
pub struct Cli {
    #[arg(long, exclusive = true, help = "Print the bundled agent skill (SKILL.md) and exit")]
    pub skill: bool,
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand)]
pub enum Commands {
    #[command(about = "What needs attention: unread chats, mentions, awaiting your reply, unread activity")]
    Inbox {
        #[arg(
            long,
            default_value = "7d",
            help = "Activity at or after this time (\"all\" for entire archive)"
        )]
        since: String,
        #[arg(
            long,
            short = 'n',
            default_value_t = 30,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum items per section (0 = all)"
        )]
        limit: usize,
        #[arg(long, help = "Sync from Teams cache before reading")]
        sync: bool,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },

    #[command(about = "Catch-up summary: unread chats, mentions, changes, missed calls, meetings, and recaps")]
    Digest {
        #[arg(
            long,
            default_value = "24h",
            help = "Activity at or after this time (\"all\" for entire archive)"
        )]
        since: String,
        #[arg(
            long,
            short = 'n',
            default_value_t = 20,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum items per section (0 = all)"
        )]
        limit: usize,
        #[arg(long, help = "Sync from Teams cache before building digest")]
        sync: bool,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },

    #[command(about = "Stream new, edited, and deleted messages in real time")]
    Watch {
        #[arg(long, help = "Limit to one chat (name fragment or id)")]
        chat: Option<String>,
        #[arg(long, help = "Only emit messages that @mention you")]
        mentions: bool,
        #[arg(long, alias = "include-events", help = "Include system events")]
        events: bool,
        #[arg(long, default_value_t = 1500, help = "Poll interval in milliseconds (minimum 200)")]
        interval: u64,
        #[arg(long, help = "Do not sync the Teams cache while watching (read archive only)")]
        no_sync: bool,
        #[arg(long, help = "Replay events starting at this time before streaming live")]
        since: Option<String>,
        #[arg(
            long,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Exit after emitting this many events (0 = stream forever)"
        )]
        count: Option<usize>,
        #[arg(long, help = "Output NDJSON (one JSON object per line)")]
        json: bool,
    },

    #[command(about = "Full-text search of archived messages", after_help = fmt::ARCHIVE_HINT)]
    Search(Box<SearchArgs>),

    #[command(about = "Messages that @mention you, newest first")]
    Mentions {
        #[command(flatten)]
        time: TimeRangeArgs,
        #[arg(long, help = "Limit to one chat (name fragment or id)")]
        chat: Option<String>,
        #[arg(long, help = "Show only mentions marked unread in Teams")]
        unread: bool,
        #[arg(
            long,
            short = 'n',
            default_value_t = 50,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum mentions to return (0 = all)"
        )]
        limit: usize,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },

    #[command(about = "Messages edited or deleted recently, with what they said before")]
    Changes {
        #[arg(
            long,
            alias = "after",
            default_value = "7d",
            help = "Changes at or after this time (\"all\" for entire archive)"
        )]
        since: String,
        #[arg(long, alias = "before", help = "Changes before this time")]
        until: Option<String>,
        #[arg(long, help = "Limit to one chat (name fragment or id)")]
        chat: Option<String>,
        #[arg(long, conflicts_with = "deleted", help = "Show only edited messages")]
        edited: bool,
        #[arg(long, conflicts_with = "edited", help = "Show only deleted messages")]
        deleted: bool,
        #[arg(
            long,
            short = 'n',
            default_value_t = 50,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum results to return (0 = all)"
        )]
        limit: usize,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },

    #[command(about = "List, export, inspect members, backfill, create, rename, read/unread, or mute chats")]
    Chat {
        #[command(subcommand)]
        action: ChatAction,
    },

    #[command(
        visible_alias = "msg",
        about = "Read, inspect, list threads/reminders, send, edit, delete, react, pin, save, or forward messages"
    )]
    Message {
        #[command(subcommand)]
        action: MessageAction,
    },

    #[command(about = "List and download shared files, images, and links")]
    File {
        #[command(subcommand)]
        action: FileAction,
    },

    #[command(
        alias = "person",
        about = "List people seen in Teams, or inspect one person by name, email, or id"
    )]
    People {
        #[arg(help = "Inspect one person (name fragment, email, or Teams id); omit to list all")]
        person: Vec<String>,
        #[arg(
            long,
            aliases = ["search", "query", "filter"],
            conflicts_with = "person",
            help = "Filter list by name, email, or job title substring"
        )]
        grep: Option<String>,
        #[arg(long, conflicts_with = "person", help = "Include bots when listing people")]
        bots: bool,
        #[arg(
            long,
            help = "[LIVE] Fill missing profile details (or look up an email/id) from Teams API into the archive"
        )]
        live: bool,
        #[arg(
            long,
            short = 'n',
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum results to return (default 50 for list, 20 for one person; 0 = all)"
        )]
        limit: Option<usize>,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },

    #[command(about = "Check live presence, set availability, or update your Teams status message")]
    Presence {
        #[command(subcommand)]
        action: Option<PresenceAction>,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },

    #[command(about = "Call history with direction, state, duration and participants")]
    Calls {
        #[command(flatten)]
        time: TimeRangeArgs,
        #[arg(
            long = "with",
            alias = "person",
            help = "Filter to calls involving this person (name, email, or id)"
        )]
        person: Option<String>,
        #[arg(long, help = "Show only missed calls")]
        missed: bool,
        #[arg(
            long,
            short = 'n',
            default_value_t = 50,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum calls to return (0 = all)"
        )]
        limit: usize,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },

    #[command(about = "Calendar meetings and meeting recaps Teams cached, newest start first")]
    Meetings {
        #[command(flatten)]
        time: TimeRangeArgs,
        #[arg(
            long,
            aliases = ["search", "query", "filter"],
            help = "Filter by subject, organizer, location, or attendee substring"
        )]
        grep: Option<String>,
        #[arg(long, help = "Show cached AI meeting recaps, summaries, and action items")]
        recaps: bool,
        #[arg(
            long,
            conflicts_with = "recaps",
            help = "[LIVE] Fetch calendar meetings for this window from Teams API into the archive"
        )]
        live: bool,
        #[arg(
            long,
            short = 'n',
            default_value_t = 50,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum meetings to return (0 = all)"
        )]
        limit: usize,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },

    #[command(about = "Copy messages from the local Teams cache into the archive", after_help = fmt::ARCHIVE_HINT)]
    Sync {
        #[arg(
            long,
            value_hint = clap::ValueHint::DirPath,
            help = "Override the Teams IndexedDB directory path"
        )]
        source: Option<String>,
        #[arg(long, help = "Re-read the Teams cache even if its file fingerprint is unchanged")]
        force: bool,
        #[arg(long, hide = true)]
        notify: bool,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },

    #[command(about = "Archive health, counts and last sync")]
    Status {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },

    #[command(
        about = "Show or manage local CLI usage counts (off by default)",
        after_help = "Use `teams stats on` for counters only. Known agent env markers and interactive TTYs are detected automatically; \
                      set TEAMS_CLI_CALLER=agent|human|unknown to override. \
                      `teams stats on --raw` also saves recent arguments locally, which may contain private text. \
                      `teams stats off` stops collection; `teams stats reset` clears counts and history."
    )]
    Stats {
        #[arg(value_parser = ["on", "off", "reset"])]
        action: Option<String>,
        #[arg(
            long,
            conflicts_with = "action",
            help = "Include local calendar days starting with DATE, today, yesterday, all, 7d, or 2w"
        )]
        since: Option<String>,
        #[arg(long, conflicts_with = "action", help = "Show only failed invocations")]
        errors: bool,
        #[arg(
            long,
            help = "With on: save up to 100 recent ok and 100 error argument lists. With reports: show saved lists"
        )]
        raw: bool,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },

    #[command(about = "Diagnose local setup: Teams cache permissions, archive, daemon, API auth, and backups")]
    Doctor {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },

    #[command(about = "Install, manage, inspect logs, or run the background daemon and local HTTP API")]
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },

    #[command(about = "Archive maintenance: backup, restore, verify, reindex, and migrations")]
    Archive {
        #[command(subcommand)]
        action: ArchiveAction,
    },

    #[command(about = "Manage scoped HTTP API bearer tokens (SHA-256 hashed; secret shown once)")]
    Token {
        #[command(subcommand)]
        action: TokenAction,
    },

    #[command(
        about = "Sign in to Microsoft Graph for SharePoint/OneDrive file uploads and downloads",
        after_help = "One-time sign-in stored privately in macOS Keychain with automatic refresh. \
                      Enables file uploads (`teams msg send --file`) and downloads (`teams file fetch`)."
    )]
    Auth {
        #[command(subcommand)]
        action: Option<AuthAction>,
        #[arg(long, help = "Output as JSON (when showing status)")]
        json: bool,
    },

    #[command(about = "Check for, install, or configure automatic teams-cli updates from GitHub")]
    Update {
        #[arg(long, help = "Check if a newer release is available without installing")]
        check: bool,
        #[arg(
            long = "version",
            value_name = "TAG",
            help = "Install a specific release tag (e.g. v0.3.0)"
        )]
        target_version: Option<String>,
        #[arg(long, help = "Reinstall even if already on the latest version")]
        force: bool,
        #[arg(
            long,
            value_name = "MODE",
            value_parser = ["on", "off", "status"],
            conflicts_with_all = ["check", "target_version", "force"],
            help = "Configure background auto-updates (on, off, or status)"
        )]
        auto: Option<String>,
        #[arg(long, help = "Output as JSON")]
        json: bool,
        #[arg(long, hide = true)]
        background_check: bool,
    },

    #[command(about = "Manage diagnostic tracing or inspect the archive and desktop cache")]
    Debug {
        #[command(subcommand)]
        action: DebugAction,
    },

    #[command(
        about = "Print shell completion scripts (bash, zsh, fish, elvish, powershell)",
        after_long_help = "Examples:\n  \
            teams completions zsh  > \"${fpath[1]}/_teams\"\n  \
            teams completions fish > ~/.config/fish/completions/teams.fish\n  \
            teams completions bash > ~/.local/share/bash-completion/completions/teams"
    )]
    Completions {
        #[arg(value_enum, help = "Target shell")]
        shell: completions::Shell,
    },

    #[command(
        about = "Sandboxed QuickJS code mode over your Teams archive, live reads, files, and guarded writes",
        after_long_help = "Examples:\n  \
            teams repl 'return inbox({ since: \"24h\" }).unreadChats.length'\n  \
            teams repl <<'EOF'\n  \
              const eng = chat(\"Engineering\");\n  \
              const hits = eng.search(\"deploy\", { since: \"7d\" }).results;\n  \
              return hits.slice(0, 3).map(m => ({ from: m.sender, ctx: around(m.id, 4).messages.length }));\n  \
            EOF\n  \
            teams repl -e 'return help()' --raw\n  \
            teams repl --reset"
    )]
    Repl(Box<ReplArgs>),

    #[command(
        alias = "skills",
        about = "Print or install the bundled teams-cli agent skill (SKILL.md)"
    )]
    Skill {
        #[command(subcommand)]
        action: Option<SkillAction>,
    },

    #[command(about = "Print the OpenAPI 3.1 JSON specification for the loopback HTTP API")]
    Openapi {
        #[arg(long, value_name = "PORT", help = "Server port to embed in the OpenAPI servers URL")]
        port: Option<u16>,
    },

    #[command(about = "Everything on one page: commands, flags, JSON shapes (for agents and scripts)")]
    Docs,

    #[command(hide = true)]
    Chats {
        #[arg(long, aliases = ["search", "query", "filter"])]
        grep: Option<String>,
        #[arg(long, alias = "type", value_parser = ["chat", "channel", "meeting", "team", "community", "system"])]
        kind: Option<String>,
        #[arg(long, alias = "include-system")]
        all: bool,
        #[arg(long, alias = "with")]
        member: Option<String>,
        #[arg(long, short = 'n', default_value_t = 40, value_parser = nonneg_int, allow_negative_numbers = true)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },

    #[command(hide = true, alias = "read")]
    Messages {
        chat: Option<String>,
        #[arg(long = "chat", hide = true, conflicts_with = "chat")]
        chat_flag: Option<String>,
        #[arg(long)]
        around: Option<String>,
        #[arg(long, default_value_t = 10, value_parser = nonneg_int, allow_negative_numbers = true)]
        context: usize,
        #[arg(long)]
        thread: Option<String>,
        #[arg(long, alias = "include-history")]
        history: bool,
        #[command(flatten)]
        time: TimeRangeArgs,
        #[arg(long = "from", alias = "sender")]
        sender: Option<String>,
        #[arg(long, short = 'n', default_value_t = 100, value_parser = nonneg_int, allow_negative_numbers = true)]
        limit: usize,
        #[arg(long)]
        compact: bool,
        #[arg(long)]
        live: bool,
        #[arg(long)]
        sync: bool,
        #[arg(long, alias = "include-events")]
        events: bool,
        #[arg(long)]
        json: bool,
    },

    #[command(hide = true, alias = "files")]
    Attachments {
        query: Vec<String>,
        #[arg(long, aliases = ["search", "query", "filter"])]
        grep: Option<String>,
        #[arg(long)]
        chat: Option<String>,
        #[arg(long, value_parser = ["file", "image", "link"])]
        kind: Option<String>,
        #[arg(long = "type")]
        file_type: Option<String>,
        #[command(flatten)]
        time: TimeRangeArgs,
        #[arg(long = "from", alias = "sender")]
        sender: Option<String>,
        #[arg(long, short = 'n', default_value_t = 50, value_parser = nonneg_int, allow_negative_numbers = true)]
        limit: usize,
        #[arg(long)]
        sync: bool,
        #[arg(long)]
        json: bool,
    },

    #[command(hide = true, alias = "download")]
    Fetch {
        target: Vec<String>,
        #[arg(long)]
        chat: Option<String>,
        #[arg(long)]
        message: Option<String>,
        #[arg(long)]
        index: Option<usize>,
        #[arg(long)]
        all: bool,
        #[arg(short = 'o', long, alias = "output")]
        out: Option<String>,
        #[arg(long)]
        force_download: bool,
        #[arg(long)]
        graph: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, default_value_t = fetch::DEFAULT_MAX_BYTES)]
        max_bytes: u64,
        #[arg(long)]
        json: bool,
    },

    #[command(name = "__complete", hide = true)]
    Complete {
        #[arg(long, default_value = "fish")]
        shell: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        words: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum ChatAction {
    #[command(alias = "ls", about = "List chats, channels and meetings by recent activity")]
    List {
        #[arg(
            long,
            aliases = ["search", "query", "filter"],
            help = "Filter chats by name fragment or exact conversation id"
        )]
        grep: Option<String>,
        #[arg(
            long,
            alias = "type",
            value_parser = ["chat", "channel", "meeting", "team", "community", "system"],
            help = "Filter by conversation kind"
        )]
        kind: Option<String>,
        #[arg(
            long,
            alias = "include-system",
            help = "Include system feeds (notifications, call logs, notes)"
        )]
        all: bool,
        #[arg(
            long,
            alias = "with",
            help = "Filter to chats that include this person (name, email, or id)"
        )]
        member: Option<String>,
        #[arg(
            long,
            short = 'n',
            default_value_t = 40,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum chats to return (0 = all)"
        )]
        limit: usize,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "List members of a chat or channel (with optional live roster fetch)")]
    Members {
        #[arg(help = "Chat name fragment or conversation id")]
        chat: String,
        #[arg(long, help = "Fetch latest roster directly from Teams API before listing")]
        live: bool,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "[LIVE] Backfill conversations and message history directly from Teams API into the archive")]
    Backfill {
        #[arg(help = "Chat name fragment or exact conversation id (omit with --all or --conversations-only)")]
        chat: Option<String>,
        #[arg(long, help = "Backfill all conversations returned by the Teams API")]
        all: bool,
        #[arg(long, help = "Only fetch messages at or after this time (e.g. 30d, 2026-01-01, all)")]
        since: Option<String>,
        #[arg(
            long,
            default_value_t = DEFAULT_BACKFILL_MAX_PAGES,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum API pages to fetch per chat (default 20)"
        )]
        max_pages: usize,
        #[arg(
            long,
            default_value_t = DEFAULT_BACKFILL_PAGE_SIZE,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Messages per API page (1..200, default 200)"
        )]
        page_size: usize,
        #[arg(
            long,
            help = "Only fetch/discover the conversation list without downloading messages"
        )]
        conversations_only: bool,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Export a chat as Markdown (all archived history by default)", after_help = fmt::ARCHIVE_HINT)]
    Export {
        #[arg(help = "Chat name fragment or conversation id")]
        chat: String,
        #[command(flatten)]
        time: TimeRangeArgs,
        #[arg(long = "from", alias = "sender", help = "Only messages from this sender")]
        sender: Option<String>,
        #[arg(long, help = "Export a single channel thread root message id")]
        thread: Option<String>,
        #[arg(long, alias = "include-events", help = "Include system events")]
        events: bool,
        #[arg(
            long,
            alias = "include-history",
            help = "Include earlier versions under edited messages"
        )]
        history: bool,
        #[arg(
            short = 'o',
            long,
            aliases = ["output", "file"],
            value_hint = clap::ValueHint::FilePath,
            help = "Write Markdown to this file (mode 0600) instead of stdout"
        )]
        out: Option<String>,
    },
    #[command(alias = "create", about = "[LIVE] Start a new 1:1 or group chat")]
    New {
        #[arg(required = true, help = "People to include (name, email, or MRI)")]
        members: Vec<String>,
        #[arg(long, help = "Optional group chat topic")]
        topic: Option<String>,
        #[command(flatten)]
        write: WriteConfirmArgs,
    },
    #[command(about = "[LIVE] Rename a group chat topic")]
    Rename {
        #[arg(help = "Chat name or conversation id")]
        chat: String,
        #[arg(help = "New chat topic")]
        topic: String,
        #[command(flatten)]
        write: WriteConfirmArgs,
    },
    #[command(about = "[LIVE] Add a member to a group chat")]
    AddMember {
        #[arg(help = "Chat name or conversation id")]
        chat: String,
        #[arg(help = "Person to add (name, email, or MRI)")]
        member: String,
        #[command(flatten)]
        write: WriteConfirmArgs,
    },
    #[command(about = "[LIVE] Remove a member from a group chat")]
    RemoveMember {
        #[arg(help = "Chat name or conversation id")]
        chat: String,
        #[arg(help = "Person to remove (name, email, or MRI)")]
        member: String,
        #[command(flatten)]
        write: WriteConfirmArgs,
    },
    #[command(about = "[LIVE] Mark a chat as read in Teams")]
    Read {
        #[arg(help = "Chat name or conversation id")]
        chat: String,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
    #[command(about = "[LIVE] Mark a chat as unread in Teams")]
    Unread {
        #[arg(help = "Chat name or conversation id")]
        chat: String,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
    #[command(about = "[LIVE] Mute notifications for a chat")]
    Mute {
        #[arg(help = "Chat name or conversation id")]
        chat: String,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
    #[command(about = "[LIVE] Unmute notifications for a chat")]
    Unmute {
        #[arg(help = "Chat name or conversation id")]
        chat: String,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
}

#[derive(Subcommand)]
pub enum MessageAction {
    #[command(
        aliases = ["read", "ls"],
        about = "Read archived messages in a chat, or around one message",
        after_help = fmt::ARCHIVE_HINT
    )]
    List {
        #[arg(help = "Chat name fragment or conversation id")]
        chat: Option<String>,
        #[arg(long = "chat", hide = true, conflicts_with = "chat")]
        chat_flag: Option<String>,
        #[arg(long, help = "Message id (or chatId/msgId) to inspect with surrounding context")]
        around: Option<String>,
        #[arg(
            long,
            default_value_t = 10,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Number of messages before and after `--around`"
        )]
        context: usize,
        #[arg(long, help = "Filter to a single channel thread root message id")]
        thread: Option<String>,
        #[arg(
            long,
            alias = "include-history",
            help = "Include earlier versions of edited messages"
        )]
        history: bool,
        #[command(flatten)]
        time: TimeRangeArgs,
        #[arg(
            long = "from",
            alias = "sender",
            help = "Only messages sent by this person (name, email, or id)"
        )]
        sender: Option<String>,
        #[arg(
            long,
            short = 'n',
            default_value_t = 100,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum messages to return (0 = all)"
        )]
        limit: usize,
        #[arg(long, help = "Abbreviate long URLs and attachment links in text output")]
        compact: bool,
        #[arg(
            long,
            help = "Fetch up to two recent pages from Teams into the archive before listing"
        )]
        live: bool,
        #[arg(long, help = "Sync from Teams cache before listing")]
        sync: bool,
        #[arg(
            long,
            alias = "include-events",
            help = "Include system events (joins, renames, calls, recordings)"
        )]
        events: bool,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(
        aliases = ["get", "view"],
        about = "Inspect a single message with full history, reactions, and attachments"
    )]
    Show {
        #[arg(help = "Message id (msgId or chatId/msgId)")]
        message: String,
        #[arg(
            long,
            help = "Chat name or conversation id (disambiguates bare msgId or required with --live)"
        )]
        chat: Option<String>,
        #[arg(long, help = "Fetch directly from Teams API into archive before showing")]
        live: bool,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "List threads in a chat or channel with reply counts and participants")]
    Threads {
        #[arg(help = "Chat or channel name fragment or conversation id")]
        chat: String,
        #[command(flatten)]
        time: TimeRangeArgs,
        #[arg(
            long,
            short = 'n',
            default_value_t = 50,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum threads to return (0 = all)"
        )]
        limit: usize,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "List archived message reminders")]
    Reminders {
        #[arg(
            long,
            short = 'n',
            default_value_t = 50,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum reminders to return (0 = all)"
        )]
        limit: usize,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Messages you saved (bookmarked), most recently saved first")]
    Saved {
        #[arg(long, help = "Include messages you later unsaved")]
        include_unsaved: bool,
        #[arg(
            long,
            short = 'n',
            default_value_t = 50,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum saved messages to return (0 = all)"
        )]
        limit: usize,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Messages pinned in chats and channels")]
    Pinned {
        #[arg(long, help = "Limit to one chat (name fragment or id)")]
        chat: Option<String>,
        #[arg(
            long,
            short = 'n',
            default_value_t = 50,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum pinned messages to return (0 = all)"
        )]
        limit: usize,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "[LIVE] Send a message with optional Markdown, @mentions, quote, images, or files")]
    Send {
        #[arg(help = "Target conversation id or unambiguous chat name")]
        target: String,
        #[arg(help = "Message body text")]
        message: Vec<String>,
        #[arg(long, help = "Read message body from stdin")]
        stdin: bool,
        #[arg(long, help = "Reply to a numeric channel thread root message id")]
        reply_to: Option<String>,
        #[arg(long, help = "Quote an existing message (msgId or chatId/msgId)")]
        quote: Option<String>,
        #[arg(long, help = "Optional post subject line")]
        subject: Option<String>,
        #[arg(long, conflicts_with = "urgent", help = "Mark message as important")]
        important: bool,
        #[arg(long, conflicts_with = "important", help = "Mark message as urgent")]
        urgent: bool,
        #[arg(long, conflicts_with = "html", help = "Render body from Markdown to Teams HTML")]
        markdown: bool,
        #[arg(
            long,
            conflicts_with = "markdown",
            help = "Send body as raw HTML instead of escaping"
        )]
        html: bool,
        #[arg(long, help = "Real @mention for a person (repeatable; name, email, or MRI)")]
        mention: Vec<String>,
        #[arg(
            long,
            value_hint = clap::ValueHint::FilePath,
            help = "Upload and embed an inline image/GIF (repeatable)"
        )]
        image: Vec<PathBuf>,
        #[arg(
            long,
            value_hint = clap::ValueHint::FilePath,
            help = "Upload to OneDrive/SharePoint and attach a file (repeatable)"
        )]
        file: Vec<PathBuf>,
        #[arg(long, help = "Explicit numeric client message id (1–32 digits)")]
        client_message_id: Option<String>,
        #[arg(long, help = "Idempotency key hashed to a stable client message id")]
        idempotency_key: Option<String>,
        #[arg(long, help = "Schedule message for a future time (e.g. 30m, 2h, 2026-12-01T09:00)")]
        at: Option<String>,
        #[command(flatten)]
        write: WriteConfirmArgs,
    },
    #[command(about = "[LIVE] Edit one of your sent messages")]
    Edit {
        #[arg(help = "Message id (msgId or chatId/msgId)")]
        message: String,
        #[arg(help = "Replacement message text")]
        text: Vec<String>,
        #[arg(long, help = "Chat name or id (optional when msgId is unique or chatId/msgId)")]
        chat: Option<String>,
        #[arg(long, help = "Read replacement body from stdin")]
        stdin: bool,
        #[arg(long, conflicts_with = "html", help = "Render body from Markdown")]
        markdown: bool,
        #[arg(long, conflicts_with = "markdown", help = "Send body as raw HTML")]
        html: bool,
        #[command(flatten)]
        write: WriteConfirmArgs,
    },
    #[command(aliases = ["del", "rm"], about = "[LIVE] Delete one of your sent messages")]
    Delete {
        #[arg(help = "Message id (msgId or chatId/msgId)")]
        message: String,
        #[arg(long, help = "Chat name or id")]
        chat: Option<String>,
        #[command(flatten)]
        write: WriteConfirmArgs,
    },
    #[command(about = "[LIVE] Add a reaction to a message")]
    React {
        #[arg(help = "Message id (msgId or chatId/msgId)")]
        message: String,
        #[arg(help = "Emoji or Teams key (e.g. 👍, ❤️, like, heart, 1f389_partypopper)")]
        reaction: String,
        #[arg(long, help = "Chat name or id")]
        chat: Option<String>,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
    #[command(about = "[LIVE] Remove a reaction from a message")]
    Unreact {
        #[arg(help = "Message id (msgId or chatId/msgId)")]
        message: String,
        #[arg(help = "Emoji or Teams key to remove")]
        reaction: String,
        #[arg(long, help = "Chat name or id")]
        chat: Option<String>,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
    #[command(about = "[LIVE] Pin a message in its chat or channel")]
    Pin {
        #[arg(help = "Message id (msgId or chatId/msgId)")]
        message: String,
        #[arg(long, help = "Chat name or id")]
        chat: Option<String>,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
    #[command(about = "[LIVE] Unpin a message")]
    Unpin {
        #[arg(help = "Message id (msgId or chatId/msgId)")]
        message: String,
        #[arg(long, help = "Chat name or id")]
        chat: Option<String>,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
    #[command(about = "[LIVE] Save (bookmark) a message")]
    Save {
        #[arg(help = "Message id (msgId or chatId/msgId)")]
        message: String,
        #[arg(long, help = "Chat name or id")]
        chat: Option<String>,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
    #[command(about = "[LIVE] Unsave a bookmarked message")]
    Unsave {
        #[arg(help = "Message id (msgId or chatId/msgId)")]
        message: String,
        #[arg(long, help = "Chat name or id")]
        chat: Option<String>,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
    #[command(about = "[LIVE] Set a reminder on a message")]
    Remind {
        #[arg(help = "Message id (msgId or chatId/msgId)")]
        message: String,
        #[arg(help = "When to remind (e.g. 30m, 2h, 1d, or 2026-12-01T09:00)")]
        at: String,
        #[arg(long, help = "Chat name or id")]
        chat: Option<String>,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
    #[command(about = "[LIVE] Remove a reminder from a message")]
    Unremind {
        #[arg(help = "Message id (msgId or chatId/msgId)")]
        message: String,
        #[arg(long, help = "Chat name or id")]
        chat: Option<String>,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
    #[command(
        alias = "drafts",
        about = "List, create, update, or delete drafts and scheduled messages"
    )]
    Draft {
        #[command(subcommand)]
        action: DraftAction,
    },
    #[command(about = "[LIVE] Forward an existing message to another chat")]
    Forward {
        #[arg(help = "Source message id (msgId or chatId/msgId)")]
        message: String,
        #[arg(help = "Destination chat name or conversation id")]
        to_chat: String,
        #[arg(long, help = "Source chat name or id")]
        from_chat: Option<String>,
        #[arg(long, help = "Optional comment above the forwarded message")]
        comment: Option<String>,
        #[arg(long, help = "Render comment from Markdown")]
        markdown: bool,
        #[arg(long, help = "Idempotency key hashed to a stable client message id")]
        idempotency_key: Option<String>,
        #[command(flatten)]
        write: WriteConfirmArgs,
    },
}

#[derive(Subcommand)]
pub enum FileAction {
    #[command(
        alias = "ls",
        about = "List files, images and links in archived messages",
        after_help = fmt::ARCHIVE_HINT
    )]
    List {
        #[arg(help = "Filter by file name or URL substring")]
        query: Vec<String>,
        #[arg(
            long,
            aliases = ["search", "query", "filter"],
            help = "Filter by file name or URL substring (alias for positional QUERY)"
        )]
        grep: Option<String>,
        #[arg(long, help = "Limit to one chat (name fragment or id)")]
        chat: Option<String>,
        #[arg(long, value_parser = ["file", "image", "link"], help = "Filter by attachment kind")]
        kind: Option<String>,
        #[arg(long = "type", help = "Filter files by extension (e.g. pdf, xlsx, zip)")]
        file_type: Option<String>,
        #[command(flatten)]
        time: TimeRangeArgs,
        #[arg(long = "from", alias = "sender", help = "Limit to one sender (name, email, or id)")]
        sender: Option<String>,
        #[arg(
            long,
            short = 'n',
            default_value_t = 50,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum files to return (0 = all)"
        )]
        limit: usize,
        #[arg(long, help = "Sync from Teams cache before listing")]
        sync: bool,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(
        alias = "download",
        about = "Download one or more shared files or pasted images on demand",
        after_help = "Downloads time out after 60 seconds without network data, not after 60 seconds total. \
                      Use --dry-run to check the size. Set --max-bytes only if you want a per-file limit."
    )]
    Fetch {
        #[arg(help = "One or more attachment URLs, message ids, or filename queries")]
        target: Vec<String>,
        #[arg(long, help = "Limit lookup to one chat (name fragment or id)")]
        chat: Option<String>,
        #[arg(long, help = "Message id (or chatId/msgId) owning the attachment(s)")]
        message: Option<String>,
        #[arg(long, help = "1-based attachment index when a message or query has multiple matches")]
        index: Option<usize>,
        #[arg(
            long,
            conflicts_with = "index",
            help = "Download all matching attachments on a message or query"
        )]
        all: bool,
        #[arg(
            short = 'o',
            long,
            alias = "output",
            value_hint = clap::ValueHint::AnyPath,
            help = "Destination file or directory path"
        )]
        out: Option<String>,
        #[arg(long, help = "Download from Microsoft even if a local OneDrive copy exists")]
        force_download: bool,
        #[arg(
            long,
            help = "Use Microsoft Graph for SharePoint or OneDrive for Business links (requires `teams auth login`)"
        )]
        graph: bool,
        #[arg(long, help = "Inspect size, MIME type, and destination without downloading")]
        dry_run: bool,
        #[arg(
            long,
            default_value_t = fetch::DEFAULT_MAX_BYTES,
            help = "Optional per-file byte limit for downloads and copies (0 = unlimited)"
        )]
        max_bytes: u64,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum PresenceAction {
    #[command(
        aliases = ["me", "check"],
        about = "[LIVE] Get your own live presence or look up people"
    )]
    Get {
        #[arg(help = "Optional people (name, email, or MRI); omit for your own presence")]
        person: Vec<String>,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "[LIVE] Set your availability (available, busy, dnd, brb, away, offline, reset)")]
    Set {
        #[arg(
            value_parser = ["available", "busy", "dnd", "brb", "away", "offline", "reset"],
            help = "Target availability"
        )]
        availability: String,
        #[arg(
            long = "for",
            help = "Optional duration or ISO expiry (e.g. 30m, 2h, 1d, 2026-12-18T10:00:00+05:30)"
        )]
        expires: Option<String>,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
    #[command(about = "[LIVE] Set or clear your Teams status message")]
    Message {
        #[command(subcommand)]
        action: PresenceMessageAction,
    },
    #[command(about = "[LIVE] Set or clear your Teams work location (office, remote, time-off, clear)")]
    Location {
        #[arg(
            value_parser = ["office", "remote", "time-off", "clear"],
            help = "Work location"
        )]
        location: String,
        #[arg(
            long = "for",
            help = "Optional duration or ISO expiry (e.g. 4h, 1d, 2026-12-18T10:00:00+05:30)"
        )]
        expires: Option<String>,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
    #[command(
        aliases = ["out-of-office", "auto-reply"],
        about = "[LIVE] Get, schedule, enable, or disable real Microsoft 365 Out-of-Office automatic replies (Graph)"
    )]
    Ooo {
        #[command(subcommand)]
        action: Option<PresenceOooAction>,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum DraftAction {
    #[command(about = "List archived drafts and scheduled messages")]
    List {
        #[arg(long, help = "Limit to one chat (name fragment or id)")]
        chat: Option<String>,
        #[arg(long, help = "Only show scheduled messages")]
        scheduled: bool,
        #[arg(
            long,
            short = 'n',
            default_value_t = 50,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum drafts to return (0 = all)"
        )]
        limit: usize,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "[LIVE] Create a draft or scheduled message")]
    Create {
        #[arg(help = "Target conversation id or unambiguous chat name")]
        target: String,
        #[arg(help = "Draft body text")]
        message: Vec<String>,
        #[arg(long, help = "Read draft body from stdin")]
        stdin: bool,
        #[arg(long, help = "Reply to a numeric channel thread root message id")]
        reply_to: Option<String>,
        #[arg(long, help = "Optional post subject line")]
        subject: Option<String>,
        #[arg(long, conflicts_with = "urgent", help = "Mark message as important")]
        important: bool,
        #[arg(long, conflicts_with = "important", help = "Mark message as urgent")]
        urgent: bool,
        #[arg(long, conflicts_with = "html", help = "Render body from Markdown")]
        markdown: bool,
        #[arg(long, conflicts_with = "markdown", help = "Send body as raw HTML")]
        html: bool,
        #[arg(long, help = "Real @mention for a person (repeatable; name, email, or MRI)")]
        mention: Vec<String>,
        #[arg(
            long,
            help = "Schedule draft to send at a future time (e.g. 30m, 2h, 2026-12-01T09:00)"
        )]
        at: Option<String>,
        #[arg(long, help = "Idempotency key hashed to a stable client message id")]
        idempotency_key: Option<String>,
        #[command(flatten)]
        write: WriteConfirmArgs,
    },
    #[command(about = "[LIVE] Update an existing draft or scheduled message")]
    Update {
        #[arg(help = "Draft id (from `teams msg draft list` or create output)")]
        draft_id: String,
        #[arg(help = "Target conversation id or unambiguous chat name")]
        target: String,
        #[arg(help = "Updated draft body text")]
        message: Vec<String>,
        #[arg(long, help = "Read draft body from stdin")]
        stdin: bool,
        #[arg(long, help = "Reply to a numeric channel thread root message id")]
        reply_to: Option<String>,
        #[arg(long, help = "Optional post subject line")]
        subject: Option<String>,
        #[arg(long, conflicts_with = "urgent", help = "Mark message as important")]
        important: bool,
        #[arg(long, conflicts_with = "important", help = "Mark message as urgent")]
        urgent: bool,
        #[arg(long, conflicts_with = "html", help = "Render body from Markdown")]
        markdown: bool,
        #[arg(long, conflicts_with = "markdown", help = "Send body as raw HTML")]
        html: bool,
        #[arg(long, help = "Real @mention for a person (repeatable; name, email, or MRI)")]
        mention: Vec<String>,
        #[arg(
            long,
            help = "Schedule draft to send at a future time (e.g. 30m, 2h, 2026-12-01T09:00)"
        )]
        at: Option<String>,
        #[command(flatten)]
        write: WriteConfirmArgs,
    },
    #[command(about = "[LIVE] Delete a draft or cancel a scheduled message")]
    Delete {
        #[arg(help = "Draft id to delete")]
        draft_id: String,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
}

#[derive(Subcommand)]
pub enum PresenceMessageAction {
    #[command(about = "[LIVE] Publish a status message")]
    Set {
        #[arg(required = true, help = "Status message text")]
        message: Vec<String>,
        #[arg(
            long = "for",
            help = "Optional duration or ISO expiry (e.g. 1h, 4h, 1d, 2026-12-18T10:00:00+05:30)"
        )]
        expires: Option<String>,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
    #[command(about = "[LIVE] Clear your status message")]
    Clear {
        #[command(flatten)]
        flags: LightWriteArgs,
    },
}

#[derive(Subcommand)]
pub enum PresenceOooAction {
    #[command(aliases = ["status", "show"], about = "[LIVE] Show current Microsoft 365 Out-of-Office settings")]
    Get {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "[LIVE] Turn on or schedule Microsoft 365 Out-of-Office automatic replies")]
    Set {
        #[arg(required = true, help = "Internal Out-of-Office reply message")]
        message: Vec<String>,
        #[arg(
            long,
            help = "Optional separate reply message for external senders (defaults to internal message)"
        )]
        external: Option<String>,
        #[arg(
            long,
            value_parser = ["all", "contacts-only", "none"],
            help = "Who outside your organization receives automatic replies [default: all]"
        )]
        audience: Option<String>,
        #[arg(
            long,
            help = "Optional schedule start time (e.g. now, 2026-12-18T09:00:00+05:30); defaults to now when --end/--for is set"
        )]
        start: Option<String>,
        #[arg(
            long,
            help = "Optional schedule end time (e.g. 2026-12-19T10:00:00+05:30); turns OOO into scheduled mode"
        )]
        end: Option<String>,
        #[arg(
            long = "for",
            help = "Optional duration or ISO end time (e.g. 8h, 2d, 2026-12-19T10:00:00+05:30); alias for --end"
        )]
        expires: Option<String>,
        #[command(flatten)]
        flags: LightWriteArgs,
    },
    #[command(
        aliases = ["clear", "disable"],
        about = "[LIVE] Turn off Microsoft 365 Out-of-Office automatic replies"
    )]
    Off {
        #[command(flatten)]
        flags: LightWriteArgs,
    },
}

#[derive(Subcommand)]
pub enum SkillAction {
    #[command(alias = "print", about = "Print the bundled SKILL.md to stdout")]
    Get,
    #[command(
        about = "Install the teams-cli skill for coding agents (canonical ~/.agents/skills + Claude Code symlink)"
    )]
    Install {
        #[arg(
            long,
            value_name = "TARGET",
            value_parser = ["general", "codex", "claude-code", "cursor", "opencode"],
            help = "Target agent: general, codex, claude-code, cursor, opencode (repeatable)"
        )]
        target: Vec<String>,
        #[arg(long, help = "Install into the current project directory instead of $HOME")]
        project: bool,
        #[arg(
            long,
            conflicts_with = "target",
            help = "Install canonical skill and link detected coding agents on this machine"
        )]
        auto: bool,
        #[arg(long, help = "Write independent copies instead of symlinking to ~/.agents/skills")]
        copy: bool,
        #[arg(long, help = "Replace an existing teams-cli skill folder not written by teams-cli")]
        replace: bool,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Rewrite previously installed copies of the teams-cli skill with this CLI's version")]
    Refresh {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Show bundled skill info and installed paths")]
    List {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum AuthAction {
    #[command(
        about = "Sign in once via Microsoft device code (or custom --client-id browser PKCE) and store refresh token in Keychain"
    )]
    Login {
        #[arg(
            long,
            help = "Print the device code sign-in URL without opening a browser (headless / SSH)"
        )]
        device_code: bool,
        #[arg(long, help = "Entra ID tenant id or domain (default: organizations)")]
        tenant: Option<String>,
        #[arg(long, help = "Override OAuth public client id (default: Microsoft Teams)")]
        client_id: Option<String>,
        #[arg(long, help = "Override space-separated OAuth scopes")]
        scope: Option<String>,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Show Microsoft Graph sign-in status, account, scopes, and token expiry")]
    Status {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Remove the stored Microsoft Graph OAuth token from Keychain")]
    Logout {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum TokenAction {
    #[command(about = "Create a scoped named bearer token (stored SHA-256 hashed; secret printed once)")]
    Create {
        #[arg(help = "Human-readable label for the token (e.g. executor, ci, bot)")]
        name: String,
        #[arg(
            long,
            value_delimiter = ',',
            help = "Comma-separated scopes (default: read). Options: read, sync, presence:read, presence:write, react, mark-read, send, modify, chat:manage"
        )]
        scope: Vec<String>,
        #[arg(
            long,
            value_delimiter = ',',
            help = "Restrict live actions for this token to these chats (resolved to exact conversation ids)"
        )]
        chats: Vec<String>,
        #[arg(long, help = "Optional expiry (e.g. 12h, 7d, 30d, 1y, 2027-01-01, or never)")]
        expires: Option<String>,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "List named bearer tokens (metadata and scopes only; secrets are never shown)")]
    List {
        #[arg(long, help = "Also show expired tokens")]
        include_expired: bool,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Revoke a named bearer token immediately by name or id")]
    Revoke {
        #[arg(help = "Token name or 8-character id")]
        target: String,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Remove all expired named tokens from api.tokens.json")]
    Prune {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum DaemonAction {
    #[command(about = "Install and start the launchd background daemon")]
    Install {
        #[arg(
            long,
            default_value_t = paths::DEFAULT_SYNC_INTERVAL,
            value_parser = min_interval,
            help = "Seconds between lightweight cache refresh checks (minimum 10)"
        )]
        interval: u64,
        #[arg(long, help = "Loopback HTTP port (default 47613 or TEAMS_CLI_PORT)")]
        port: Option<u16>,
        #[arg(
            long,
            help = "Enable scoped live write routes on the HTTP API (runs an interactive Keychain check)"
        )]
        allow_writes: bool,
    },
    #[command(about = "Stop and remove the launchd background daemon")]
    Uninstall,
    #[command(about = "Restart the installed launchd background daemon")]
    Restart,
    #[command(about = "Show launchd daemon state as JSON")]
    Status,
    #[command(about = "Show recent daemon log lines")]
    Logs {
        #[arg(
            long,
            short = 'n',
            default_value_t = 50,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Number of lines to display from the end of daemon.log"
        )]
        lines: usize,
        #[arg(long, short = 'f', help = "Follow daemon.log as new lines are appended")]
        follow: bool,
    },
    #[command(about = "Run the sync loop and local HTTP API in the current process")]
    Run {
        #[arg(long, help = "Loopback HTTP port (default 47613 or TEAMS_CLI_PORT)")]
        port: Option<u16>,
        #[arg(
            long,
            default_value_t = paths::DEFAULT_SYNC_INTERVAL,
            value_parser = min_interval,
            help = "Seconds between lightweight cache refresh checks (minimum 10)"
        )]
        interval: u64,
        #[arg(long, help = "Serve the HTTP API without periodic syncing")]
        no_sync: bool,
        #[arg(long, help = "Enable scoped live write routes on the HTTP API")]
        allow_writes: bool,
        #[arg(
            long = "log-stderr",
            alias = "foreground",
            help = "Write daemon logs to stderr instead of daemon.log"
        )]
        log_stderr: bool,
    },
}

#[derive(Subcommand)]
pub enum ArchiveAction {
    #[command(about = "Write a consistent verified backup of the archive")]
    Backup {
        #[arg(
            short = 'o',
            long,
            alias = "output",
            value_hint = clap::ValueHint::FilePath,
            help = "Destination path (`.sqlite3` or `.sqlite3.xz`); omit for scheduled backup directory"
        )]
        out: Option<String>,
    },
    #[command(about = "Replace the archive with a verified backup (dry run unless --yes)")]
    Restore {
        #[arg(
            value_hint = clap::ValueHint::FilePath,
            help = "Path to the `.sqlite3` or `.sqlite3.xz` backup file"
        )]
        backup: String,
        #[arg(long, help = "Perform the restore (omit for dry-run verification)")]
        yes: bool,
        #[arg(
            long,
            help = "Do not save a safety backup of the current archive before replacing it"
        )]
        no_safety_backup: bool,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Prove the archive (or one backup FILE) reads end to end; exit 1 if not")]
    Verify {
        #[arg(
            value_hint = clap::ValueHint::FilePath,
            help = "Specific `.sqlite3` or `.sqlite3.xz` backup file to verify"
        )]
        file: Option<String>,
        #[arg(long, help = "Skip verifying files in the backups directory")]
        no_backups: bool,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Re-render every archived message with the current renderer")]
    Reindex,
    #[command(about = "Repair departed or placeholder user names in people, messages, and chats from archive history")]
    RepairPeople {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "Show archive schema version, applied migration ledger, and any pending upgrades")]
    Migrations {
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum DebugAction {
    #[command(about = "Turn private CLI and daemon tracing on or off, or show the local trace path")]
    Trace {
        #[arg(default_value = "status", value_parser = ["on", "off", "status"])]
        mode: String,
    },
    #[command(about = "Raw Teams records kept in the archive")]
    Records {
        #[arg(help = "Raw store source name (omit to list available sources)")]
        source: Option<String>,
        #[arg(long, help = "Filter to a single record key")]
        key: Option<String>,
        #[arg(long, help = "Only versions captured at or after this time")]
        since: Option<String>,
        #[arg(long, help = "Return every captured version instead of only the latest per key")]
        all_versions: bool,
        #[arg(
            long,
            short = 'n',
            default_value_t = 50,
            value_parser = nonneg_int,
            allow_negative_numbers = true,
            help = "Maximum records to return (0 = all)"
        )]
        limit: usize,
        #[arg(long, help = "Output as JSON")]
        json: bool,
    },
    #[command(about = "List IndexedDB databases and object stores in the live Teams cache")]
    Stores,
    #[command(about = "Dump decoded JSON records from a specific database and store")]
    Dump {
        #[arg(help = "Substring matching a Teams IndexedDB database name")]
        db: String,
        #[arg(help = "Exact object store name")]
        store: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateNoticeMode {
    None,
    CheckOnly,
    Full,
}

impl Commands {
    pub fn is_json_output(&self) -> bool {
        match self {
            Commands::Inbox { json, .. }
            | Commands::Digest { json, .. }
            | Commands::Watch { json, .. }
            | Commands::Mentions { json, .. }
            | Commands::Changes { json, .. }
            | Commands::People { json, .. }
            | Commands::Calls { json, .. }
            | Commands::Meetings { json, .. }
            | Commands::Sync { json, .. }
            | Commands::Status { json }
            | Commands::Stats { json, .. }
            | Commands::Doctor { json }
            | Commands::Update { json, .. }
            | Commands::Chats { json, .. }
            | Commands::Messages { json, .. }
            | Commands::Attachments { json, .. }
            | Commands::Fetch { json, .. } => *json,
            Commands::Search(args) => args.json,
            Commands::Repl(args) => args.json,
            Commands::Presence { action, json } => match action {
                None => *json,
                Some(PresenceAction::Get { json: gj, .. }) => *gj || *json,
                Some(PresenceAction::Set { flags, .. }) | Some(PresenceAction::Location { flags, .. }) => {
                    flags.json || *json
                }
                Some(PresenceAction::Message { action: ma }) => match ma {
                    PresenceMessageAction::Set { flags, .. } | PresenceMessageAction::Clear { flags } => {
                        flags.json || *json
                    }
                },
                Some(PresenceAction::Ooo { action: oa, json: oj }) => match oa {
                    None => *oj || *json,
                    Some(PresenceOooAction::Get { json: gj }) => *gj || *oj || *json,
                    Some(PresenceOooAction::Set { flags, .. } | PresenceOooAction::Off { flags }) => {
                        flags.json || *oj || *json
                    }
                },
            },
            Commands::Chat { action } => match action {
                ChatAction::List { json, .. }
                | ChatAction::Members { json, .. }
                | ChatAction::Backfill { json, .. } => *json,
                ChatAction::Export { .. } => false,
                ChatAction::New { write, .. }
                | ChatAction::Rename { write, .. }
                | ChatAction::AddMember { write, .. }
                | ChatAction::RemoveMember { write, .. } => write.json,
                ChatAction::Read { flags, .. }
                | ChatAction::Unread { flags, .. }
                | ChatAction::Mute { flags, .. }
                | ChatAction::Unmute { flags, .. } => flags.json,
            },
            Commands::Message { action } => match action {
                MessageAction::List { json, .. }
                | MessageAction::Show { json, .. }
                | MessageAction::Threads { json, .. }
                | MessageAction::Reminders { json, .. }
                | MessageAction::Saved { json, .. }
                | MessageAction::Pinned { json, .. } => *json,
                MessageAction::Send { write, .. }
                | MessageAction::Edit { write, .. }
                | MessageAction::Delete { write, .. }
                | MessageAction::Forward { write, .. } => write.json,
                MessageAction::React { flags, .. }
                | MessageAction::Unreact { flags, .. }
                | MessageAction::Pin { flags, .. }
                | MessageAction::Unpin { flags, .. }
                | MessageAction::Save { flags, .. }
                | MessageAction::Unsave { flags, .. }
                | MessageAction::Remind { flags, .. }
                | MessageAction::Unremind { flags, .. } => flags.json,
                MessageAction::Draft { action: da } => match da {
                    DraftAction::List { json, .. } => *json,
                    DraftAction::Create { write, .. } | DraftAction::Update { write, .. } => write.json,
                    DraftAction::Delete { flags, .. } => flags.json,
                },
            },
            Commands::File { action } => match action {
                FileAction::List { json, .. } | FileAction::Fetch { json, .. } => *json,
            },
            Commands::Archive { action } => match action {
                ArchiveAction::Restore { json, .. }
                | ArchiveAction::Verify { json, .. }
                | ArchiveAction::RepairPeople { json }
                | ArchiveAction::Migrations { json } => *json,
                ArchiveAction::Backup { .. } | ArchiveAction::Reindex => false,
            },
            Commands::Token { action } => match action {
                TokenAction::Create { json, .. }
                | TokenAction::List { json, .. }
                | TokenAction::Revoke { json, .. }
                | TokenAction::Prune { json } => *json,
            },
            Commands::Auth { action, json } => match action {
                None => *json,
                Some(
                    AuthAction::Login { json: j, .. } | AuthAction::Status { json: j } | AuthAction::Logout { json: j },
                ) => *j || *json,
            },
            Commands::Skill { action } => match action {
                None | Some(SkillAction::Get) => false,
                Some(
                    SkillAction::Install { json, .. } | SkillAction::Refresh { json } | SkillAction::List { json },
                ) => *json,
            },
            Commands::Debug { .. }
            | Commands::Daemon { .. }
            | Commands::Completions { .. }
            | Commands::Openapi { .. }
            | Commands::Docs
            | Commands::Complete { .. } => false,
        }
    }

    pub fn update_notice_mode(&self) -> UpdateNoticeMode {
        match self {
            Commands::Docs
            | Commands::Openapi { .. }
            | Commands::Skill { .. }
            | Commands::Repl(_)
            | Commands::Stats { .. }
            | Commands::Watch { .. }
            | Commands::Complete { .. }
            | Commands::Completions { .. }
            | Commands::Debug { .. }
            | Commands::Token { .. }
            | Commands::Auth { .. }
            | Commands::Update { .. }
            | Commands::Chat {
                action: ChatAction::Export { .. },
            }
            | Commands::Daemon {
                action: DaemonAction::Run { .. } | DaemonAction::Status | DaemonAction::Logs { follow: true, .. },
            } => UpdateNoticeMode::None,
            Commands::Sync { json, notify, .. } => {
                if *json || *notify {
                    UpdateNoticeMode::None
                } else {
                    UpdateNoticeMode::Full
                }
            }
            Commands::Status { json } => {
                if *json {
                    UpdateNoticeMode::None
                } else {
                    UpdateNoticeMode::CheckOnly
                }
            }
            _ => {
                if self.is_json_output() {
                    UpdateNoticeMode::None
                } else {
                    UpdateNoticeMode::Full
                }
            }
        }
    }
}

pub enum CliError {
    Api(api::ApiError),
    Live(LiveError),
    Runtime(String),
}

impl From<api::ApiError> for CliError {
    fn from(e: api::ApiError) -> Self {
        CliError::Api(e)
    }
}

impl From<LiveError> for CliError {
    fn from(e: LiveError) -> Self {
        CliError::Live(e)
    }
}

impl From<archive::ArchiveError> for CliError {
    fn from(e: archive::ArchiveError) -> Self {
        CliError::Runtime(e.to_string())
    }
}

fn nonneg_int(v: &str) -> Result<usize, String> {
    let n: i64 = v.trim().parse().map_err(|_| format!("'{v}' is not a whole number"))?;
    if n < 0 {
        return Err(format!("must be 0 or more, not {n}"));
    }
    Ok(n as usize)
}

fn min_interval(v: &str) -> Result<u64, String> {
    let n: u64 = v
        .trim()
        .parse()
        .map_err(|_| format!("'{v}' is not a positive number of seconds"))?;
    if n < MIN_SYNC_INTERVAL {
        return Err(format!(
            "interval must be at least {MIN_SYNC_INTERVAL} seconds, not {n}"
        ));
    }
    Ok(n)
}

fn maybe_sync_before_read(do_sync: bool) -> Result<(), CliError> {
    if do_sync {
        sync::run_sync(None, false, false).map_err(CliError::Runtime)?;
    }
    Ok(())
}

fn open_optional_archive() -> Result<Option<rusqlite::Connection>, CliError> {
    if paths::archive_path().exists() {
        Ok(Some(api::open_archive_readonly()?))
    } else {
        Ok(None)
    }
}

fn read_text_arg(words: Vec<String>, stdin: bool) -> Result<String, CliError> {
    if stdin {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| CliError::Runtime(e.to_string()))?;
        Ok(buf)
    } else {
        Ok(words.join(" "))
    }
}

pub(crate) fn load_file_paths(
    paths_list: &[PathBuf],
    max_count: usize,
    max_bytes: u64,
) -> Result<Vec<FileUpload>, CliError> {
    if paths_list.len() > max_count {
        return Err(CliError::Live(LiveError::bad(format!(
            "Too many Files ({}; max {max_count} per message).",
            paths_list.len()
        ))));
    }
    let mut out = Vec::with_capacity(paths_list.len());
    for raw_path in paths_list {
        let expanded = paths::expanduser(&raw_path.to_string_lossy());
        let meta = fs::metadata(&expanded)
            .map_err(|e| CliError::Live(LiveError::bad(format!("Cannot stat '{}': {e}", expanded.display()))))?;
        if !meta.is_file() {
            return Err(CliError::Live(LiveError::bad(format!(
                "File '{}' is not a regular file.",
                expanded.display()
            ))));
        }
        if meta.len() == 0 {
            return Err(CliError::Live(LiveError::bad(format!(
                "File '{}' is empty.",
                expanded.display()
            ))));
        }
        if meta.len() > max_bytes {
            return Err(CliError::Live(LiveError::bad(format!(
                "File '{}' is {} bytes (max {max_bytes} bytes).",
                expanded.display(),
                meta.len()
            ))));
        }
        let _ = fs::File::open(&expanded)
            .map_err(|e| CliError::Live(LiveError::bad(format!("Cannot read '{}': {e}", expanded.display()))))?;
        let name = expanded
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| CliError::Live(LiveError::bad(format!("Invalid file path '{}'.", expanded.display()))))?
            .to_string();
        let ct = compose::guess_mime_from_filename(&name).to_string();
        out.push(FileUpload::from_path(name, ct, expanded, meta.len()));
    }
    Ok(out)
}

pub(crate) fn load_media_paths(
    paths_list: &[PathBuf],
    max_count: usize,
    max_bytes: usize,
    kind: &str,
) -> Result<Vec<MediaUpload>, CliError> {
    if paths_list.len() > max_count {
        return Err(CliError::Live(LiveError::bad(format!(
            "Too many {kind}s ({}; max {max_count} per message).",
            paths_list.len()
        ))));
    }
    let mut out = Vec::with_capacity(paths_list.len());
    for raw_path in paths_list {
        let expanded = paths::expanduser(&raw_path.to_string_lossy());
        let meta = fs::metadata(&expanded)
            .map_err(|e| CliError::Live(LiveError::bad(format!("Cannot stat '{}': {e}", expanded.display()))))?;
        if !meta.is_file() {
            return Err(CliError::Live(LiveError::bad(format!(
                "{kind} '{}' is not a regular file.",
                expanded.display()
            ))));
        }
        if meta.len() > max_bytes as u64 {
            return Err(CliError::Live(LiveError::bad(format!(
                "{kind} '{}' is {} bytes (max {max_bytes} bytes).",
                expanded.display(),
                meta.len()
            ))));
        }
        let file = fs::File::open(&expanded)
            .map_err(|e| CliError::Live(LiveError::bad(format!("Cannot read '{}': {e}", expanded.display()))))?;
        let mut bytes = Vec::with_capacity((meta.len() as usize).min(max_bytes));
        file.take((max_bytes + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| CliError::Live(LiveError::bad(format!("Cannot read '{}': {e}", expanded.display()))))?;
        if bytes.len() > max_bytes {
            return Err(CliError::Live(LiveError::bad(format!(
                "{kind} '{}' exceeds max size of {max_bytes} bytes.",
                expanded.display()
            ))));
        }
        let name = expanded
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| CliError::Live(LiveError::bad(format!("Invalid file path '{}'.", expanded.display()))))?
            .to_string();
        let ct = compose::guess_mime_from_filename(&name).to_string();
        out.push(MediaUpload {
            filename: name,
            content_type: ct,
            bytes,
        });
    }
    Ok(out)
}

pub fn run(cli: Cli) -> Result<i32, CliError> {
    if cli.skill {
        print!("{}", skill::skill_text());
        return Ok(0);
    }
    let Some(command) = cli.command else {
        return Err(CliError::Api(api::ApiError::bad(
            "missing_subcommand",
            "Missing subcommand. Run `teams --help`, `teams docs`, or `teams --skill`.",
        )));
    };
    match command {
        Commands::Stats {
            action,
            since,
            errors,
            raw,
            json,
        } => {
            crate::stats::run(action.as_deref(), since.as_deref(), errors, raw, json)?;
            Ok(0)
        }
        Commands::Docs => {
            print!("{}", docs_text());
            Ok(0)
        }
        Commands::Openapi { port } => {
            fmt::print_json(&crate::openapi::spec(port));
            Ok(0)
        }
        Commands::Skill { action } => run_skill(action),
        Commands::Repl(args) => run_repl(*args),
        Commands::Complete { shell, words } => {
            let cmd = Cli::command();
            completions::print_complete(&cmd, &words, &shell);
            Ok(0)
        }
        Commands::Sync {
            source,
            force,
            notify,
            json,
        } => {
            let src_p = source.as_deref().map(PathBuf::from);
            let stats = sync::run_sync(src_p.as_deref(), notify, force).map_err(CliError::Runtime)?;
            if json {
                fmt::print_json(&stats);
                return Ok(0);
            }
            if let Some(sk) = stats.get("skipped").and_then(|v| v.as_str()) {
                println!("Nothing to do: {sk} (use --force to re-read anyway).");
            } else {
                let dur = stats.get("duration_ms").and_then(|v| v.as_f64()).unwrap_or(0.0) / 1000.0;
                println!(
                    "Synced in {dur:.1}s: {} new, {} edited, {} deleted, {} new chats (Teams cache holds {} messages).",
                    stats.get("messages_new").and_then(|v| v.as_i64()).unwrap_or(0),
                    stats.get("messages_edited").and_then(|v| v.as_i64()).unwrap_or(0),
                    stats.get("messages_deleted").and_then(|v| v.as_i64()).unwrap_or(0),
                    stats.get("conversations_new").and_then(|v| v.as_i64()).unwrap_or(0),
                    stats.get("cache_messages").and_then(|v| v.as_i64()).unwrap_or(0),
                );
            }
            if let Some(bk) = stats.get("backup").and_then(|v| v.as_str()) {
                println!("Backup written: {bk}");
            }
            if let Some(be) = stats.get("backup_error").and_then(|v| v.as_str()) {
                eprintln!("teams: backup failed: {be}");
                return Ok(1);
            }
            Ok(0)
        }
        Commands::Status { json } => {
            let conn = api::open_archive_readonly()?;
            let mut s = api::status(&conn)?;
            s["daemon"] = launchd::status();
            s["graphAuth"] = crate::live::graph_auth::status();
            s["autoUpdate"] = update::auto_update_status();
            let healthy = s["healthy"].as_bool().unwrap_or(false);
            if json {
                fmt::print_json(&s);
                return Ok(if healthy { 0 } else { 1 });
            }
            let c = &s["counts"];
            println!(
                "Archive   {}  ({:.1} MB)",
                s["archive"]["path"].as_str().unwrap_or(""),
                s["archive"]["sizeBytes"].as_f64().unwrap_or(0.0) / 1e6
            );
            println!(
                "Contents  {} messages in {} chats, {} people, {} revisions, {} attachments",
                c["messages"], c["chats"], c["people"], c["revisions"], c["attachments"]
            );
            println!(
                "Range     {}  ->  {}",
                s["range"]["oldest"].as_str().unwrap_or("-"),
                s["range"]["newest"].as_str().unwrap_or("-")
            );
            println!(
                "Kept      {} messages that Teams no longer has in its cache",
                c["preservedAfterTeamsDropped"]
            );
            if !s["lastSync"].is_null() {
                let msg = s["lastSync"]["message"]
                    .as_str()
                    .map(|m| format!(" ({m})"))
                    .unwrap_or_default();
                println!(
                    "Last sync {} at {}{msg}",
                    s["lastSync"]["status"].as_str().unwrap_or(""),
                    s["lastSync"]["finishedAt"].as_str().unwrap_or("")
                );
            }
            if !s["lastSuccessfulSync"].is_null() && s["lastSuccessfulSync"]["startedAt"] != s["lastSync"]["startedAt"]
            {
                println!(
                    "Last OK   {}",
                    s["lastSuccessfulSync"]["finishedAt"].as_str().unwrap_or("")
                );
            }
            println!(
                "Checked   {} (cache unchanged since the last sync is skipped)",
                s["lastChecked"].as_str().unwrap_or("never")
            );
            let d = &s["daemon"];
            if d["loaded"].as_bool().unwrap_or(false) {
                println!(
                    "Daemon    {} (pid {})",
                    d["state"].as_str().unwrap_or("?"),
                    d["pid"].as_str().unwrap_or("?")
                );
            } else {
                println!("Daemon    not installed - run `teams daemon install`");
            }
            let g = &s["graphAuth"];
            if g["authenticated"].as_bool().unwrap_or(false) {
                println!(
                    "Graph     signed in as {}",
                    g["account"].as_str().unwrap_or("active account")
                );
            } else {
                println!("Graph     not signed in - run `teams auth login` for file uploads & downloads");
            }
            let au = &s["autoUpdate"];
            let au_state = if au["enabled"].as_bool().unwrap_or(false) {
                "on"
            } else {
                "off"
            };
            if let Some(to_v) = au["lastAutoUpdatedTo"].as_str() {
                println!("Auto-upd  {au_state} (last upgraded to v{to_v})");
            } else {
                println!("Auto-upd  {au_state} (configure with `teams update --auto on|off`)");
            }
            println!(
                "Backups   {} (latest: {})",
                s["backups"]["count"],
                s["backups"]["latest"].as_str().unwrap_or("none")
            );
            if let Some(latest) = update::peek_cached_update() {
                println!("Update    v{latest} available - run `teams update`");
            }
            if let Some(probs) = s["problems"].as_array() {
                for p in probs {
                    if let Some(ps) = p.as_str() {
                        println!("!         {ps}");
                    }
                }
            }
            Ok(if healthy { 0 } else { 1 })
        }
        Commands::Doctor { json } => {
            let res = doctor::run_diagnostics();
            let ok = res["ok"].as_bool().unwrap_or(false);
            if json {
                fmt::print_json(&res);
                return Ok(if ok { 0 } else { 1 });
            }
            println!(
                "teams-cli {} (schema v{}) — {}",
                res["version"].as_str().unwrap_or(VERSION),
                res["schemaVersion"],
                if ok { "OK" } else { "ISSUES FOUND" }
            );
            for c in res["checks"].as_array().into_iter().flatten() {
                let tag = if c["ok"].as_bool().unwrap_or(false) {
                    "ok"
                } else {
                    "FAIL"
                };
                println!(
                    "  [{tag:<4}] {:<14} {}",
                    c["name"].as_str().unwrap_or(""),
                    c["summary"].as_str().unwrap_or("")
                );
                if let Some(hint) = c["hint"].as_str().filter(|s| !s.is_empty()) {
                    println!("         -> {hint}");
                }
            }
            Ok(if ok { 0 } else { 1 })
        }
        Commands::Chat { action } => run_chat(action),
        Commands::Message { action } => run_message(action),
        Commands::File { action } => run_file(action),
        Commands::Presence { action, json } => run_presence(action, json),
        Commands::Chats {
            grep,
            kind,
            all,
            member,
            limit,
            json,
        } => run_chat(ChatAction::List {
            grep,
            kind,
            all,
            member,
            limit,
            json,
        }),
        Commands::Messages {
            chat,
            chat_flag,
            around,
            context,
            thread,
            history,
            time,
            sender,
            limit,
            compact,
            live,
            sync,
            events,
            json,
        } => run_message(MessageAction::List {
            chat: chat.or(chat_flag),
            chat_flag: None,
            around,
            context,
            thread,
            history,
            time,
            sender,
            limit,
            compact,
            live,
            sync,
            events,
            json,
        }),
        Commands::Attachments {
            query,
            grep,
            chat,
            kind,
            file_type,
            time,
            sender,
            limit,
            sync,
            json,
        } => run_file(FileAction::List {
            query,
            grep,
            chat,
            kind,
            file_type,
            time,
            sender,
            limit,
            sync,
            json,
        }),
        Commands::Fetch {
            target,
            chat,
            message,
            index,
            all,
            out,
            force_download,
            graph,
            dry_run,
            max_bytes,
            json,
        } => run_file(FileAction::Fetch {
            target,
            chat,
            message,
            index,
            all,
            out,
            force_download,
            graph,
            dry_run,
            max_bytes,
            json,
        }),
        Commands::Digest {
            since,
            limit,
            sync,
            json,
        } => run_digest(&since, limit, sync, json),
        Commands::Watch {
            chat,
            mentions,
            events,
            interval,
            no_sync,
            since,
            count,
            json,
        } => run_watch(chat, mentions, events, interval, no_sync, since, count, json),
        Commands::Search(args) => {
            let SearchArgs {
                query,
                chat,
                relevance,
                history,
                count,
                has_attachments,
                time,
                sender,
                limit,
                full,
                compact,
                sync,
                events,
                json,
            } = *args;
            maybe_sync_before_read(sync)?;
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            let q = query.join(" ");
            let r = api::search(
                &conn,
                Some(&q),
                chat.as_deref(),
                sender.as_deref(),
                time.since.as_deref(),
                time.until.as_deref(),
                limit,
                if relevance { "relevance" } else { "recent" },
                events,
                history,
                count,
                has_attachments,
            )?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            fmt::note_empty_archive_result(&r);
            if count {
                println!("{}", r["matched"]);
                fmt::note_senders(r.get("senders"), sender.as_deref());
                return Ok(0);
            }
            let results = r["results"].as_array().cloned().unwrap_or_default();
            for m in &results {
                let hist = m.get("matchedInHistory").and_then(|v| v.as_bool()).unwrap_or(false);
                let mut mc = m.clone();
                if hist && let Some(obj) = mc.as_object_mut() {
                    obj.insert("snippet".into(), Value::Null);
                }
                let mut text =
                    fmt::fmt_message_opts(&mc, "", m.get("chatName").and_then(|v| v.as_str()), full, compact);
                if hist {
                    if let Some((head, rest)) = text.split_once('\n') {
                        text = format!("{head}  (matched earlier version)\n{rest}");
                    } else {
                        text.push_str("  (matched earlier version)");
                    }
                }
                println!("{text}");
            }
            let noun = if r["query"].is_string() { "matches" } else { "messages" };
            let hint = if r["truncated"].as_bool().unwrap_or(false) {
                " (use --limit 0 for all)"
            } else {
                ""
            };
            println!("\n# {} of {} {noun} in the archive{hint}", results.len(), r["matched"]);
            fmt::note_senders(r.get("senders"), sender.as_deref());
            Ok(0)
        }
        Commands::Changes {
            since,
            until,
            chat,
            edited,
            deleted,
            limit,
            json,
        } => {
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            let what = if edited {
                "edited"
            } else if deleted {
                "deleted"
            } else {
                "all"
            };
            let r = api::changes(&conn, Some(&since), until.as_deref(), chat.as_deref(), what, limit)?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            let items = r["changes"].as_array().cloned().unwrap_or_default();
            for m in &items {
                println!(
                    "{}",
                    fmt::fmt_message(m, "", m.get("chatName").and_then(|v| v.as_str()))
                );
            }
            let hint = if r["truncated"].as_bool().unwrap_or(false) {
                " (use --limit 0 for all)"
            } else {
                ""
            };
            println!(
                "\n# {} of {} edited or deleted messages{hint}",
                items.len(),
                r["matched"]
            );
            Ok(0)
        }
        Commands::People {
            person,
            grep,
            bots,
            live: do_live,
            limit,
            json,
        } => {
            if do_live {
                let live = LiveService::default();
                let principal = Principal::cli();
                if person.is_empty() {
                    let _ = live.hydrate_people(&principal, &[], true)?;
                } else {
                    let q = person.join(" ");
                    let _ = live.hydrate_people(&principal, &[q], false)?;
                }
            }
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            if !person.is_empty() {
                let r = api::person(&conn, &person.join(" "), limit.unwrap_or(20))?;
                if json {
                    fmt::print_json(&r);
                    return Ok(0);
                }
                let p = &r["person"];
                if let Some(others) = r["otherMatches"].as_array().filter(|o| !o.is_empty()) {
                    let ns: Vec<String> = others
                        .iter()
                        .map(|o| {
                            let name = o["name"]
                                .as_str()
                                .or(o["email"].as_str())
                                .or(o["id"].as_str())
                                .unwrap_or("?");
                            format!("{name} ({})", o["messagesInArchive"])
                        })
                        .collect();
                    eprintln!(
                        "# Using {}. Other matches: {}",
                        Quoted(p["name"].as_str().unwrap_or("?")),
                        ns.join(", ")
                    );
                }
                let email = p["email"].as_str().map(|e| format!("  <{e}>")).unwrap_or_default();
                let former = if p["departed"].as_bool().unwrap_or(false) {
                    "  [former]"
                } else {
                    ""
                };
                println!("{}{email}{former}", p["name"].as_str().unwrap_or("?"));
                let role: Vec<&str> = [p["jobTitle"].as_str(), p["department"].as_str()]
                    .into_iter()
                    .flatten()
                    .filter(|s| !s.is_empty())
                    .collect();
                if !role.is_empty() {
                    println!("{}", role.join(" · "));
                }
                println!("id        {}", p["id"].as_str().unwrap_or(""));
                if let Some(dep_at) = p["departedAt"].as_str() {
                    println!("status    former (detected {dep_at})");
                }
                println!(
                    "messages  {}  (first {}, last {})",
                    p["messagesInArchive"],
                    p["firstContact"].as_str().unwrap_or("-"),
                    p["lastContact"].as_str().unwrap_or("-")
                );
                println!("\n# Shared chats ({})", r["totalSharedChats"]);
                if let Some(sc) = r["sharedChats"].as_array() {
                    for c in sc {
                        let cname: String = c["name"].as_str().unwrap_or("").chars().take(60).collect();
                        println!(
                            "{}  {:<9} {:>5} from them  {cname:<60}  {}",
                            short(c["lastActivityMs"].as_i64()),
                            c["kind"].as_str().unwrap_or(""),
                            c["messagesFromPerson"].as_i64().unwrap_or(0),
                            c["id"].as_str().unwrap_or("")
                        );
                    }
                }
                println!("\n# Recent files and links ({})", r["totalAttachments"]);
                if let Some(rf) = r["recentFiles"].as_array() {
                    for f in rf {
                        let k = f["kind"].as_str().unwrap_or("");
                        let u = f["url"].as_str().unwrap_or("");
                        let n = f["name"].as_str().unwrap_or("");
                        let name = if k == "image" || n == u || n.is_empty() {
                            String::new()
                        } else {
                            format!("{n}  ")
                        };
                        let where_s = f["chatName"].as_str().or(f["chatId"].as_str()).unwrap_or("");
                        println!("[{}] [{k}] {name}{u}  @ {where_s}", short(f["timeMs"].as_i64()));
                    }
                }
                return Ok(0);
            }
            let r = api::people(&conn, grep.as_deref(), limit.unwrap_or(50), bots)?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            if let Some(ps) = r["people"].as_array() {
                for p in ps {
                    let raw_name = p["name"].as_str().unwrap_or("?");
                    let label = if p["departed"].as_bool().unwrap_or(false) {
                        format!("{raw_name} [former]")
                    } else {
                        raw_name.to_string()
                    };
                    let n: String = label.chars().take(34).collect();
                    let e: String = p["email"].as_str().unwrap_or("").chars().take(40).collect();
                    let j: String = p["jobTitle"].as_str().unwrap_or("").chars().take(30).collect();
                    println!(
                        "{n:<34} {e:<40} {j:<30} {:>5}",
                        p["messagesInArchive"].as_i64().unwrap_or(0)
                    );
                }
            }
            Ok(0)
        }
        Commands::Inbox {
            since,
            limit,
            sync,
            json,
        } => {
            maybe_sync_before_read(sync)?;
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            let r = views::inbox(&conn, Some(&since), limit)?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            let n = &r["counts"];
            println!(
                "# Inbox since {}: {} unread chats, {} mentions, {} awaiting your reply, {} unread activity",
                r["since"].as_str().unwrap_or("ever"),
                n["unreadChats"],
                n["mentions"],
                n["awaitingReply"],
                n["unreadActivities"]
            );
            println!("\n## Unread chats ({})", n["unreadChats"]);
            for u in r["unreadChats"].as_array().into_iter().flatten() {
                println!(
                    "{}  {:>3} new  {}  [{}]",
                    short(u["lastMessageMs"].as_i64()),
                    u["unreadCount"].as_i64().unwrap_or(0),
                    u["chatName"].as_str().or(u["chatId"].as_str()).unwrap_or(""),
                    u["chatId"].as_str().unwrap_or("")
                );
                println!(
                    "    {}: {}",
                    u["lastSender"].as_str().unwrap_or("?"),
                    fmt::line_preview(u["lastText"].as_str(), 100)
                );
            }
            println!("\n## Mentions ({})", n["mentions"]);
            for m in r["mentions"].as_array().into_iter().flatten() {
                let mark = if m["isRead"].as_bool() == Some(false) { "*" } else { " " };
                println!(
                    "{mark} {}  {}  @ {}  [{}]",
                    short(m["timeMs"].as_i64()),
                    m["sender"].as_str().filter(|s| !s.is_empty()).unwrap_or("?"),
                    m["chatName"].as_str().or(m["chatId"].as_str()).unwrap_or(""),
                    m["messageId"].as_str().unwrap_or("")
                );
                println!("    {}", fmt::line_preview(m["text"].as_str(), 100));
            }
            println!("\n## Awaiting your reply ({})", n["awaitingReply"]);
            for w in r["awaitingReply"].as_array().into_iter().flatten() {
                println!(
                    "{}  {}  [{}]",
                    short(w["lastMessageMs"].as_i64()),
                    w["chatName"].as_str().or(w["chatId"].as_str()).unwrap_or(""),
                    w["chatId"].as_str().unwrap_or("")
                );
                println!(
                    "    {}: {}",
                    w["lastSender"].as_str().unwrap_or("?"),
                    fmt::line_preview(w["lastText"].as_str(), 100)
                );
            }
            println!("\n## Unread activity ({})", n["unreadActivities"]);
            for x in r["unreadActivities"].as_array().into_iter().flatten() {
                let kind = match (x["activityType"].as_str(), x["activitySubtype"].as_str()) {
                    (Some(a), Some(b)) if !b.is_empty() => format!("{a}/{b}"),
                    (Some(a), _) => a.to_string(),
                    _ => "activity".to_string(),
                };
                println!(
                    "{}  {kind}  {}  @ {}",
                    short(x["timeMs"].as_i64()),
                    x["sender"].as_str().unwrap_or("?"),
                    x["chatName"].as_str().or(x["chatId"].as_str()).unwrap_or("-")
                );
                if let Some(pv) = x["preview"].as_str().filter(|s| !s.is_empty()) {
                    println!("    {}", fmt::line_preview(Some(pv), 100));
                }
            }
            Ok(0)
        }
        Commands::Mentions {
            time,
            chat,
            unread,
            limit,
            json,
        } => {
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            let r = views::mentions(
                &conn,
                time.since.as_deref(),
                time.until.as_deref(),
                chat.as_deref(),
                unread,
                limit,
            )?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            for m in r["mentions"].as_array().into_iter().flatten() {
                let mark = match m["isRead"].as_bool() {
                    Some(false) => "unread",
                    Some(true) => "read",
                    None => "?",
                };
                println!(
                    "[{}] ({mark}) {}  @ {}  [{}]",
                    short(m["timeMs"].as_i64()),
                    m["sender"].as_str().filter(|s| !s.is_empty()).unwrap_or("?"),
                    m["chatName"].as_str().or(m["chatId"].as_str()).unwrap_or(""),
                    m["messageId"].as_str().unwrap_or("")
                );
                println!(
                    "{}",
                    fmt::indent(
                        m["text"].as_str().filter(|s| !s.is_empty()).unwrap_or("(no text)"),
                        "    "
                    )
                );
            }
            fmt::print_more(&r, "mentions", "mentions");
            Ok(0)
        }
        Commands::Calls {
            time,
            person,
            missed,
            limit,
            json,
        } => {
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            let r = views::calls(
                &conn,
                time.since.as_deref(),
                time.until.as_deref(),
                person.as_deref(),
                missed,
                limit,
            )?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            for c in r["calls"].as_array().into_iter().flatten() {
                let who: Vec<&str> = c["participants"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|p| p["name"].as_str().or(p["id"].as_str()).unwrap_or("?"))
                    .collect();
                let wh = c["chatName"].as_str().map(|s| format!("  @ {s}")).unwrap_or_default();
                println!(
                    "[{}] {:<8} {:<9} {:>7}  {}{wh}",
                    short(c["timeMs"].as_i64()),
                    c["direction"].as_str().unwrap_or("?"),
                    c["state"].as_str().unwrap_or("?"),
                    fmt::duration(c["durationSeconds"].as_i64()),
                    who.join(", ")
                );
            }
            fmt::print_more(&r, "calls", "calls");
            Ok(0)
        }
        Commands::Meetings {
            time,
            grep,
            recaps,
            live: do_live,
            limit,
            json,
        } => {
            if do_live && !recaps {
                let live = LiveService::default();
                let principal = Principal::cli();
                let _ = live.hydrate_calendar(&principal, time.since.as_deref(), time.until.as_deref())?;
            }
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            if recaps {
                let r = views::recaps(
                    &conn,
                    time.since.as_deref(),
                    time.until.as_deref(),
                    grep.as_deref(),
                    limit,
                )?;
                if json {
                    fmt::print_json(&r);
                    return Ok(0);
                }
                for rc in r["recaps"].as_array().into_iter().flatten() {
                    let start_s = short(rc["startMs"].as_i64());
                    let subj = rc["subject"].as_str().unwrap_or("(untitled meeting)");
                    println!("[{start_s}] {subj}");
                    if let Some(org) = rc["organizer"].as_str() {
                        println!("    organizer: {org}");
                    }
                    if let Some(ss) = rc["shortSummary"].as_str().filter(|s| !s.is_empty()) {
                        println!("{}", fmt::indent(ss, "    "));
                    }
                    if let Some(items) = rc["summary"].as_array().filter(|a| !a.is_empty()) {
                        println!("    Summary:");
                        for item in items {
                            if let Some(s) = item.as_str() {
                                println!("      - {s}");
                            }
                        }
                    }
                    if let Some(actions) = rc["actionItems"].as_array().filter(|a| !a.is_empty()) {
                        println!("    Action items:");
                        for item in actions {
                            if let Some(s) = item.as_str() {
                                println!("      - [ ] {s}");
                            }
                        }
                    }
                }
                fmt::print_more(&r, "recaps", "meeting recaps");
                return Ok(0);
            }
            let r = views::meetings(
                &conn,
                time.since.as_deref(),
                time.until.as_deref(),
                grep.as_deref(),
                limit,
            )?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            for m in r["meetings"].as_array().into_iter().flatten() {
                let start_s = short(m["startMs"].as_i64());
                let mut end_s = m["endMs"]
                    .as_i64()
                    .map(|t| short(Some(t)))
                    .unwrap_or_else(|| "?".to_string());
                if start_s.len() >= 10 && end_s.len() >= 16 && start_s[..10] == end_s[..10] {
                    end_s = end_s[11..].to_string();
                }
                println!(
                    "[{start_s} – {end_s}] {}",
                    m["subject"].as_str().unwrap_or("(no subject)")
                );
                let loc = m["location"].as_str().map(|l| format!(" · {l}")).unwrap_or_default();
                let att_n = m["attendees"].as_array().map(|a| a.len()).unwrap_or(0);
                println!(
                    "    organizer {} · you: {} · {att_n} attendees{loc}",
                    m["organizer"].as_str().unwrap_or("?"),
                    m["myResponse"].as_str().unwrap_or("?")
                );
                let mut link = m["joinUrl"].as_str().unwrap_or("").to_string();
                if let Some(cid) = m["chatId"].as_str() {
                    if !link.is_empty() {
                        link.push_str("  ");
                    }
                    link.push_str(&format!("chat {cid}"));
                }
                if !link.is_empty() {
                    println!("    {link}");
                }
            }
            fmt::print_more(&r, "meetings", "meetings");
            Ok(0)
        }
        Commands::Archive { action } => run_archive(action),
        Commands::Daemon { action } => run_daemon(action),
        Commands::Token { action } => run_token(action),
        Commands::Auth { action, json } => run_auth(action.unwrap_or(AuthAction::Status { json }), json),
        Commands::Debug { action } => run_debug(action),
        Commands::Completions { shell } => {
            print!("{}", completions::generate_script(shell));
            Ok(0)
        }
        Commands::Update {
            check,
            target_version,
            force,
            auto,
            json,
            background_check,
        } => {
            if background_check {
                update::run_background_check();
                return Ok(0);
            }
            if let Some(mode) = auto {
                let st = update::set_auto_update(&mode).map_err(CliError::Runtime)?;
                if json {
                    fmt::print_json(&st);
                } else {
                    let state = if st["enabled"].as_bool().unwrap_or(false) {
                        "on"
                    } else {
                        "off"
                    };
                    println!("Background auto-updates: {state}");
                    if let (Some(from_v), Some(to_v)) =
                        (st["lastAutoUpdatedFrom"].as_str(), st["lastAutoUpdatedTo"].as_str())
                    {
                        println!("Last auto-update: v{from_v} -> v{to_v}");
                    }
                    if let Some(err) = st["lastError"].as_str() {
                        println!("Last auto-update error: {err}");
                    }
                }
                return Ok(0);
            }
            let opts = update::UpdateOptions {
                check_only: check,
                version: target_version,
                force,
            };
            let outcome = update::run_update(&opts).map_err(CliError::Runtime)?;
            if json {
                fmt::print_json(&outcome.to_json());
            } else {
                let color =
                    std::io::IsTerminal::is_terminal(&std::io::stdout()) && std::env::var_os("NO_COLOR").is_none();
                let (bold, dim, green, reset) = if color {
                    ("\x1b[1m", "\x1b[2m", "\x1b[32m", "\x1b[0m")
                } else {
                    ("", "", "", "")
                };
                if outcome.updated {
                    println!(
                        "{bold}teams-cli v{} -> v{}{reset} {dim}({}){reset}",
                        outcome.current_version, outcome.target_version, outcome.target_triple
                    );
                    if let Some(ref hash) = outcome.sha256 {
                        let short_h = &hash[..hash.len().min(12)];
                        println!("  {green}{:<12}{reset} sha256 {short_h}...", "verified");
                    }
                    println!("  {green}{:<12}{reset} {}", "installed", outcome.binary_path);
                    if outcome.daemon_restarted {
                        println!("  {green}{:<12}{reset} restarted", "daemon");
                    }
                    if outcome.skills_refreshed > 0 {
                        println!(
                            "  {green}{:<12}{reset} refreshed ({})",
                            "skills", outcome.skills_refreshed
                        );
                    } else if let Some(ref serr) = outcome.skills_refresh_error {
                        println!("  {dim}{:<12}{reset} refresh skipped ({serr})", "skills");
                    }
                    if !crate::live::graph_auth::is_authenticated() {
                        println!(
                            "  {dim}{:<12}{reset} run `teams auth login` once for file uploads & downloads",
                            "tip"
                        );
                    }
                } else if outcome.update_available {
                    println!(
                        "{bold}teams-cli v{} -> v{}{reset} {dim}(update available){reset}",
                        outcome.current_version, outcome.target_version
                    );
                    println!("  {dim}{:<12}{reset} teams update", "run");
                } else {
                    println!(
                        "{bold}teams-cli v{}{reset} {green}(up to date){reset}",
                        outcome.current_version
                    );
                }
            }
            if let Some(ref err) = outcome.daemon_restart_error {
                eprintln!("teams: daemon restart failed ({err}); run `teams daemon restart`");
                return Ok(1);
            }
            Ok(0)
        }
    }
}

fn run_digest(since: &str, limit: usize, do_sync: bool, json: bool) -> Result<i32, CliError> {
    maybe_sync_before_read(do_sync)?;
    let conn = api::open_archive_readonly()?;
    api::require_data(&conn)?;
    let r = views::digest(&conn, Some(since), limit)?;
    if json {
        fmt::print_json(&r);
        return Ok(0);
    }
    let c = &r["counts"];
    println!(
        "# Digest since {}: {} unread chats, {} mentions, {} awaiting reply, {} changes, {} missed calls, {} meetings, {} recaps",
        r["since"].as_str().unwrap_or(since),
        c["unreadChats"],
        c["mentions"],
        c["awaitingReply"],
        c["changes"],
        c["missedCalls"],
        c["meetings"],
        c["recaps"],
    );
    if let Some(arr) = r["unreadChats"].as_array().filter(|a| !a.is_empty()) {
        println!("\n## Unread chats ({})", c["unreadChats"]);
        for u in arr {
            println!(
                "{}  {:>3} new  {}  [{}]",
                short(u["lastMessageMs"].as_i64()),
                u["unreadCount"].as_i64().unwrap_or(0),
                u["chatName"].as_str().or(u["chatId"].as_str()).unwrap_or(""),
                u["chatId"].as_str().unwrap_or("")
            );
            println!(
                "    {}: {}",
                u["lastSender"].as_str().unwrap_or("?"),
                fmt::line_preview(u["lastText"].as_str(), 100)
            );
        }
    }
    if let Some(arr) = r["mentions"].as_array().filter(|a| !a.is_empty()) {
        println!("\n## Mentions ({})", c["mentions"]);
        fmt::print_items(arr, "timeMs", |m| {
            if m["isRead"].as_bool() == Some(false) {
                "  (unread)".to_string()
            } else {
                String::new()
            }
        });
    }
    if let Some(arr) = r["changes"].as_array().filter(|a| !a.is_empty()) {
        println!("\n## Edited / deleted ({})", c["changes"]);
        for m in arr {
            println!("{}", fmt::fmt_message_opts(m, "", m["chatName"].as_str(), false, true));
        }
    }
    if let Some(arr) = r["missedCalls"].as_array().filter(|a| !a.is_empty()) {
        println!("\n## Missed calls ({})", c["missedCalls"]);
        for x in arr {
            let from = x["originator"]["name"].as_str().unwrap_or("?");
            println!("[{}] Missed call from {from}", short(x["timeMs"].as_i64()));
        }
    }
    if let Some(arr) = r["meetings"].as_array().filter(|a| !a.is_empty()) {
        println!("\n## Meetings ({})", c["meetings"]);
        for m in arr {
            println!(
                "[{}] {}  ({})",
                short(m["startMs"].as_i64()),
                m["subject"].as_str().unwrap_or("(no subject)"),
                m["organizer"].as_str().unwrap_or("?")
            );
        }
    }
    if let Some(arr) = r["recaps"].as_array().filter(|a| !a.is_empty()) {
        println!("\n## Meeting recaps ({})", c["recaps"]);
        for rc in arr {
            println!(
                "[{}] {}",
                short(rc["startMs"].as_i64()),
                rc["subject"].as_str().unwrap_or("(untitled meeting)")
            );
            if let Some(ss) = rc["shortSummary"].as_str().filter(|s| !s.is_empty()) {
                println!("    {}", fmt::line_preview(Some(ss), 140));
            }
        }
    }
    if let Some(ls) = r["archiveFreshness"]["lastSyncAt"].as_str() {
        println!("\n# archive synced at {ls}");
    }
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn run_watch(
    chat: Option<String>,
    mentions: bool,
    events: bool,
    interval_ms: u64,
    no_sync: bool,
    since: Option<String>,
    count: Option<usize>,
    json: bool,
) -> Result<i32, CliError> {
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let since_ms = api::parse_when_or_error(since.as_deref(), false)?;
    let conn = api::open_archive_readonly()?;
    api::require_data(&conn)?;
    let filter = watch::resolve_watch_filter(&conn, chat.as_deref(), mentions, events)?;
    let mut cursor = watch::WatchCursor::from_conn(&conn, since_ms)?;
    drop(conn);

    let stop = Arc::new(AtomicBool::new(false));
    let stop_sig = Arc::clone(&stop);
    let _ = ctrlc::set_handler(move || {
        stop_sig.store(true, Ordering::SeqCst);
    });

    let poll = Duration::from_millis(interval_ms.max(200));
    let src_dir = paths::source_dir();
    let mut last_fp = if no_sync {
        String::new()
    } else {
        sync::source_fingerprint(&src_dir)
    };
    let mut emitted = 0usize;
    let max_events = count.filter(|&n| n > 0);
    let mut stdout = std::io::stdout();

    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if !no_sync {
            let fp = sync::source_fingerprint(&src_dir);
            if fp != last_fp && sync::run_sync(None, false, false).is_ok() {
                last_fp = fp;
            }
        }
        if let Ok(conn) = api::open_archive_readonly()
            && let Ok(batch) = watch::poll_events(&conn, &mut cursor, &filter)
        {
            for ev in batch {
                if json {
                    let _ = writeln!(stdout, "{}", json_codec::to_string(&ev.data));
                } else {
                    let _ = writeln!(stdout, "{}", watch::format_event_text(&ev));
                }
                let _ = stdout.flush();
                emitted += 1;
                if let Some(lim) = max_events
                    && emitted >= lim
                {
                    return Ok(0);
                }
            }
        }
        let step = Duration::from_millis(100);
        let mut slept = Duration::ZERO;
        while slept < poll && !stop.load(Ordering::SeqCst) {
            let chunk = step.min(poll - slept);
            std::thread::sleep(chunk);
            slept += chunk;
        }
    }
    Ok(0)
}

fn run_chat(action: ChatAction) -> Result<i32, CliError> {
    let live = LiveService::default();
    let principal = Principal::cli();
    match action {
        ChatAction::List {
            grep,
            kind,
            all,
            member,
            limit,
            json,
        } => {
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            let r = api::list_chats(&conn, grep.as_deref(), kind.as_deref(), limit, all, member.as_deref())?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            if let Some(mm) = r.get("memberMatches").and_then(|v| v.as_array())
                && mm.len() > 1
            {
                let names: Vec<&str> = mm
                    .iter()
                    .take(8)
                    .filter_map(|m| m["name"].as_str().or(m["email"].as_str()).or(m["id"].as_str()))
                    .collect();
                eprintln!(
                    "# --member {} matched {} people: {}. Use a fuller name or their email to pick one.",
                    Quoted(member.as_deref().unwrap_or("")),
                    mm.len(),
                    names.join(", ")
                );
            }
            let chats = r["chats"].as_array().cloned().unwrap_or_default();
            for c in &chats {
                let name: String = c["name"].as_str().unwrap_or("").chars().take(70).collect();
                println!(
                    "{}  {:<9} {:>5}  {:<70}  {}",
                    short(c["lastActivityMs"].as_i64()),
                    c["kind"].as_str().unwrap_or(""),
                    c["messageCount"].as_i64().unwrap_or(0),
                    name,
                    c["id"].as_str().unwrap_or("")
                );
            }
            let total = r["total"].as_u64().unwrap_or(0) as usize;
            if total > chats.len() {
                println!("... {} more (use --limit 0 for all)", total - chats.len());
            }
            Ok(0)
        }
        ChatAction::Members {
            chat,
            live: do_live,
            json,
        } => {
            if do_live {
                let conn_opt = open_optional_archive()?;
                let resolved = resolve::resolve_chat(conn_opt.as_ref(), &chat, Strictness::Loose)
                    .map_err(|e| CliError::Runtime(e.to_string()))?
                    .0;
                drop(conn_opt);
                let _ = live.hydrate_thread_metadata(&principal, &resolved.id)?;
            }
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            let r = api::chat_members(&conn, &chat)?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            let c = &r["chat"];
            println!(
                "# {}  ({}, {} members)\n",
                c["name"].as_str().unwrap_or(""),
                c["kind"].as_str().unwrap_or(""),
                r["total"]
            );
            for m in r["members"].as_array().into_iter().flatten() {
                let raw_name = m["name"].as_str().unwrap_or(m["id"].as_str().unwrap_or("?"));
                let label = if m["departed"].as_bool().unwrap_or(false) {
                    format!("{raw_name} [former]")
                } else {
                    raw_name.to_string()
                };
                let n: String = label.chars().take(34).collect();
                let e: String = m["email"].as_str().unwrap_or("").chars().take(40).collect();
                let j: String = m["jobTitle"].as_str().unwrap_or("").chars().take(26).collect();
                println!(
                    "{n:<34} {e:<40} {j:<26} {:>5} msgs  {}",
                    m["messagesInChat"].as_i64().unwrap_or(0),
                    m["id"].as_str().unwrap_or("")
                );
            }
            Ok(0)
        }
        ChatAction::Backfill {
            chat,
            all,
            since,
            max_pages,
            page_size,
            conversations_only,
            json,
        } => {
            let conn_opt = open_optional_archive()?;
            let archive_src = conn_opt.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let r = live.backfill(
                archive_src,
                &principal,
                BackfillRequest {
                    chat,
                    all,
                    since,
                    max_pages,
                    page_size,
                    conversations_only,
                    skip_thread_metadata: false,
                },
            )?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            let trunc = if r["truncated"].as_bool().unwrap_or(false) {
                " (hit --max-pages; rerun with a larger --max-pages for older history)"
            } else {
                ""
            };
            println!(
                "Backfilled {} messages ({} new, {} edited, {} deleted) across {} pages ({} conversations fetched, {} new){trunc}.",
                r["messagesFetched"],
                r["messagesNew"],
                r["messagesEdited"],
                r["messagesDeleted"],
                r["pages"],
                r["conversationsFetched"],
                r["conversationsNew"],
            );
            Ok(0)
        }
        ChatAction::Export {
            chat,
            time,
            sender,
            thread,
            events,
            history,
            out,
        } => {
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            let md = export::export_markdown(
                &conn,
                &chat,
                time.since.as_deref(),
                time.until.as_deref(),
                sender.as_deref(),
                events,
                history,
                thread.as_deref(),
            )?;
            if let Some(out_s) = out {
                let dest = paths::expanduser(&out_s);
                paths::atomic_write_text(&dest, &md).map_err(|e| CliError::Runtime(e.to_string()))?;
                eprintln!("Wrote {}", dest.display());
            } else {
                print!("{md}");
            }
            Ok(0)
        }
        ChatAction::New { members, topic, write } => {
            let conn = open_optional_archive()?;
            let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let res = live.create_chat(
                archive,
                &principal,
                CreateChatRequest {
                    members,
                    topic,
                    dry_run: write.is_dry_run(),
                },
            )?;
            if write.json {
                fmt::print_json(&res);
                return Ok(0);
            }
            if res["dryRun"].as_bool().unwrap_or(false) {
                println!(
                    "[dry run] Would create chat with {} member(s).",
                    res["members"].as_array().map_or(0, Vec::len)
                );
                println!("Re-run with {}=1 and --yes to execute.", policy::ENABLE_WRITES_ENV);
                return Ok(0);
            }
            println!(
                "Created chat {}.",
                res["conversationId"].as_str().unwrap_or("(pending)")
            );
            Ok(0)
        }
        ChatAction::Rename { chat, topic, write } => {
            let conn = open_optional_archive()?;
            let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let res = live.rename_chat(
                archive,
                &principal,
                RenameChatRequest {
                    chat,
                    topic,
                    dry_run: write.is_dry_run(),
                },
            )?;
            if write.json {
                fmt::print_json(&res);
                return Ok(0);
            }
            if res["dryRun"].as_bool().unwrap_or(false) {
                println!(
                    "[dry run] Would rename {} to {}.",
                    res["chatName"].as_str().unwrap_or(""),
                    Quoted(res["topic"].as_str().unwrap_or(""))
                );
                println!("Re-run with {}=1 and --yes to execute.", policy::ENABLE_WRITES_ENV);
                return Ok(0);
            }
            println!(
                "Renamed {} ({}) to {}.",
                res["previousName"].as_str().unwrap_or(""),
                res["conversationId"].as_str().unwrap_or(""),
                Quoted(res["topic"].as_str().unwrap_or(""))
            );
            Ok(0)
        }
        ChatAction::AddMember { chat, member, write } => {
            let conn = open_optional_archive()?;
            let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let res = live.change_member(
                archive,
                &principal,
                MemberChangeRequest {
                    chat,
                    member,
                    add: true,
                    dry_run: write.is_dry_run(),
                },
            )?;
            if write.json {
                fmt::print_json(&res);
                return Ok(0);
            }
            if res["dryRun"].as_bool().unwrap_or(false) {
                println!(
                    "[dry run] Would add {} to {}.",
                    res["member"]["name"].as_str().unwrap_or(""),
                    res["chatName"].as_str().unwrap_or("")
                );
                println!("Re-run with {}=1 and --yes to execute.", policy::ENABLE_WRITES_ENV);
                return Ok(0);
            }
            println!(
                "Added {} to {} ({}).",
                res["member"]["name"].as_str().unwrap_or(""),
                res["chatName"].as_str().unwrap_or(""),
                res["conversationId"].as_str().unwrap_or("")
            );
            Ok(0)
        }
        ChatAction::RemoveMember { chat, member, write } => {
            let conn = open_optional_archive()?;
            let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let res = live.change_member(
                archive,
                &principal,
                MemberChangeRequest {
                    chat,
                    member,
                    add: false,
                    dry_run: write.is_dry_run(),
                },
            )?;
            if write.json {
                fmt::print_json(&res);
                return Ok(0);
            }
            if res["dryRun"].as_bool().unwrap_or(false) {
                println!(
                    "[dry run] Would remove {} from {}.",
                    res["member"]["name"].as_str().unwrap_or(""),
                    res["chatName"].as_str().unwrap_or("")
                );
                println!("Re-run with {}=1 and --yes to execute.", policy::ENABLE_WRITES_ENV);
                return Ok(0);
            }
            println!(
                "Removed {} from {} ({}).",
                res["member"]["name"].as_str().unwrap_or(""),
                res["chatName"].as_str().unwrap_or(""),
                res["conversationId"].as_str().unwrap_or("")
            );
            Ok(0)
        }
        ChatAction::Read { chat, flags } => run_chat_read_state(&live, &principal, chat, flags, true),
        ChatAction::Unread { chat, flags } => run_chat_read_state(&live, &principal, chat, flags, false),
        ChatAction::Mute { chat, flags } => run_chat_mute_state(&live, &principal, chat, flags, true),
        ChatAction::Unmute { chat, flags } => run_chat_mute_state(&live, &principal, chat, flags, false),
    }
}

fn run_chat_read_state(
    live: &LiveService,
    principal: &Principal,
    chat: String,
    flags: LightWriteArgs,
    mark_read: bool,
) -> Result<i32, CliError> {
    let conn = open_optional_archive()?;
    let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
    let res = live.set_read_state(
        archive,
        principal,
        ChatStateRequest {
            chat,
            dry_run: flags.dry_run,
        },
        mark_read,
    )?;
    if flags.json {
        fmt::print_json(&res);
        return Ok(0);
    }
    let verb = if mark_read { "read" } else { "unread" };
    if res["dryRun"].as_bool().unwrap_or(false) {
        println!(
            "[dry run] Would mark {} as {verb}.",
            res["chatName"].as_str().unwrap_or("")
        );
    } else {
        println!(
            "Marked {} ({}) as {verb}.",
            res["chatName"].as_str().unwrap_or(""),
            res["conversationId"].as_str().unwrap_or("")
        );
    }
    Ok(0)
}

fn run_chat_mute_state(
    live: &LiveService,
    principal: &Principal,
    chat: String,
    flags: LightWriteArgs,
    muted: bool,
) -> Result<i32, CliError> {
    let conn = open_optional_archive()?;
    let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
    let res = live.set_mute_state(
        archive,
        principal,
        ChatStateRequest {
            chat,
            dry_run: flags.dry_run,
        },
        muted,
    )?;
    if flags.json {
        fmt::print_json(&res);
        return Ok(0);
    }
    let verb = if muted { "Muted" } else { "Unmuted" };
    if res["dryRun"].as_bool().unwrap_or(false) {
        println!(
            "[dry run] Would set muted={muted} on {}.",
            res["chatName"].as_str().unwrap_or("")
        );
    } else {
        println!(
            "{verb} {} ({}).",
            res["chatName"].as_str().unwrap_or(""),
            res["conversationId"].as_str().unwrap_or("")
        );
    }
    Ok(0)
}

fn run_message(action: MessageAction) -> Result<i32, CliError> {
    let live = LiveService::default();
    let principal = Principal::cli();
    match action {
        MessageAction::List {
            chat,
            chat_flag,
            around,
            context,
            thread,
            history,
            time,
            sender,
            limit,
            compact,
            live: do_live,
            sync: do_sync,
            events,
            json,
        } => {
            let chat = chat.or(chat_flag);
            maybe_sync_before_read(do_sync)?;
            if do_live {
                let target_chat = chat.clone().or_else(|| {
                    around
                        .as_deref()
                        .and_then(|a| a.rsplit_once('/').map(|(c, _)| c.to_string()))
                });
                if let Some(c) = target_chat {
                    let conn_opt = open_optional_archive()?;
                    let archive_src = conn_opt.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
                    let _ = live.backfill(
                        archive_src,
                        &principal,
                        BackfillRequest {
                            chat: Some(c),
                            all: false,
                            since: time.since.clone(),
                            max_pages: 2,
                            page_size: DEFAULT_BACKFILL_PAGE_SIZE,
                            conversations_only: false,
                            skip_thread_metadata: true,
                        },
                    )?;
                }
            }
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            let r = api::read_messages(
                &conn,
                chat.as_deref(),
                time.since.as_deref(),
                time.until.as_deref(),
                sender.as_deref(),
                limit,
                events,
                thread.as_deref(),
                history,
                around.as_deref(),
                context,
            )?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            let c = &r["chat"];
            if let Some(others) = r["otherMatches"].as_array().filter(|o| !o.is_empty()) {
                eprintln!("# Using {}. Other matches:", Quoted(c["name"].as_str().unwrap_or("")));
                for o in others {
                    eprintln!(
                        "#   {}  [{}]",
                        o["name"].as_str().unwrap_or(""),
                        o["id"].as_str().unwrap_or("")
                    );
                }
            }
            let msgs = r["messages"].as_array().cloned().unwrap_or_default();
            if let Some(target) = r.get("aroundMessageId").and_then(|v| v.as_str()) {
                println!(
                    "# {}  ({}, {} messages around {target})\n",
                    c["name"].as_str().unwrap_or(""),
                    c["kind"].as_str().unwrap_or(""),
                    msgs.len()
                );
                if r["hasBefore"].as_bool().unwrap_or(false) {
                    println!("# earlier messages exist\n");
                }
                for m in &msgs {
                    let pfx = if m["id"].as_str() == Some(target) { ">>> " } else { "" };
                    println!("{}", fmt::fmt_message_opts(m, pfx, None, false, compact));
                }
                if r["hasAfter"].as_bool().unwrap_or(false) {
                    println!("\n# later messages exist");
                }
                return Ok(0);
            }
            fmt::note_empty_archive_result(&r);
            println!(
                "# {}  ({}, showing {} of {} archived messages)\n",
                c["name"].as_str().unwrap_or(""),
                c["kind"].as_str().unwrap_or(""),
                msgs.len(),
                r["matched"]
            );
            if c["kind"].as_str() == Some("channel") {
                fmt::print_threaded_opts(&msgs, compact);
            } else {
                for m in &msgs {
                    println!("{}", fmt::fmt_message_opts(m, "", None, false, compact));
                }
            }
            if r["truncated"].as_bool().unwrap_or(false) {
                let matched = r["matched"].as_u64().unwrap_or(0) as usize;
                println!(
                    "\n# {} earlier messages not shown (use --limit 0 or --since)",
                    matched.saturating_sub(msgs.len())
                );
            }
            Ok(0)
        }
        MessageAction::Show {
            message,
            chat,
            live: do_live,
            json,
        } => {
            if do_live {
                let conn_opt = open_optional_archive()?;
                let resolved = resolve::resolve_message_scoped(
                    conn_opt.as_ref(),
                    chat.as_deref(),
                    &message,
                    resolve::ResolveScope::unrestricted(),
                )
                .map_err(|e| CliError::Runtime(e.to_string()))?;
                drop(conn_opt);
                let _ = live.fetch_live_message(
                    &principal,
                    &resolved.conversation_id,
                    &resolved.message_id,
                    resolved.thread_root.as_deref(),
                )?;
            }
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            let r = api::show_message(&conn, chat.as_deref(), &message)?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            let m = &r["message"];
            let chat_name = m["chatName"].as_str().or(r["chat"]["name"].as_str()).unwrap_or("");
            println!("{}", fmt::fmt_message_opts(m, "", Some(chat_name), true, false));
            println!("    chatId: {}", m["chatId"].as_str().unwrap_or(""));
            if let Some(tid) = m["threadId"].as_str().filter(|s| !s.is_empty()) {
                println!(
                    "    threadId: {tid}  ({} replies)",
                    m["replyCount"].as_i64().unwrap_or(0)
                );
            }
            if let Some(reacts) = m["reactions"].as_array().filter(|a| !a.is_empty()) {
                println!("    reactions:");
                for rx in reacts {
                    let users: Vec<&str> = rx["users"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect();
                    println!(
                        "      {} ({}): {}",
                        rx["emoji"].as_str().unwrap_or("?"),
                        rx["count"].as_i64().unwrap_or(0),
                        users.join(", ")
                    );
                }
            }
            Ok(0)
        }
        MessageAction::Threads {
            chat,
            time,
            limit,
            json,
        } => {
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            let r = api::list_threads(&conn, &chat, time.since.as_deref(), time.until.as_deref(), limit)?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            let c = &r["chat"];
            println!(
                "# {}  ({}, {} threads)\n",
                c["name"].as_str().unwrap_or(""),
                c["kind"].as_str().unwrap_or(""),
                r["matched"]
            );
            for t in r["threads"].as_array().into_iter().flatten() {
                let subj = t["subject"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(" — {s}"))
                    .unwrap_or_default();
                println!(
                    "[{}] {}  ({} replies)  [thread:{}]{subj}",
                    short(t["lastReplyAtMs"].as_i64().or_else(|| t["startedAtMs"].as_i64())),
                    t["sender"].as_str().unwrap_or("?"),
                    t["replyCount"].as_i64().unwrap_or(0),
                    t["threadId"].as_str().unwrap_or("")
                );
                if let Some(pv) = t["preview"].as_str().filter(|s| !s.is_empty()) {
                    println!("    {pv}");
                }
                if let Some(lp) = t["lastReplyPreview"].as_str().filter(|s| !s.is_empty()) {
                    println!("    ↳ {}: {lp}", t["lastReplySender"].as_str().unwrap_or("?"));
                }
            }
            fmt::print_more(&r, "threads", "threads");
            Ok(0)
        }
        MessageAction::Reminders { limit, json } => {
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            let r = views::reminders(&conn, limit)?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            let items = r["reminders"].as_array().cloned().unwrap_or_default();
            fmt::print_items(&items, "dueAtMs", |x| {
                x["dueAt"].as_str().map(|d| format!("  (due {d})")).unwrap_or_default()
            });
            fmt::print_more(&r, "reminders", "reminders");
            Ok(0)
        }
        MessageAction::Saved {
            include_unsaved,
            limit,
            json,
        } => {
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            let r = views::saved(&conn, include_unsaved, limit)?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            let items = r["saved"].as_array().cloned().unwrap_or_default();
            fmt::print_items(&items, "savedAtMs", |x| {
                let mut s = String::new();
                if x["unsaved"].as_bool().unwrap_or(false) {
                    s.push_str("  (unsaved)");
                }
                if x["deleted"].as_bool().unwrap_or(false) {
                    s.push_str("  (message deleted)");
                }
                s
            });
            fmt::print_more(&r, "saved", "saved messages");
            Ok(0)
        }
        MessageAction::Pinned { chat, limit, json } => {
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            let r = views::pinned(&conn, chat.as_deref(), limit)?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            let items = r["pinned"].as_array().cloned().unwrap_or_default();
            fmt::print_items(&items, "timeMs", |_| String::new());
            fmt::print_more(&r, "pinned", "pinned messages");
            Ok(0)
        }
        MessageAction::Send {
            target,
            message,
            stdin,
            reply_to,
            quote,
            subject,
            important,
            urgent,
            markdown,
            html,
            mention,
            image,
            file,
            client_message_id,
            idempotency_key,
            at,
            write,
        } => {
            let text = read_text_arg(message, stdin)?;
            let images = load_media_paths(
                &image,
                crate::live::service::messages::MAX_IMAGES_PER_MESSAGE,
                ams::MAX_IMAGE_BYTES,
                "Image",
            )?;
            let files = load_file_paths(
                &file,
                crate::live::service::messages::MAX_FILES_PER_MESSAGE,
                sharepoint::MAX_FILE_BYTES,
            )?;
            let format = if html {
                BodyFormat::Html
            } else if markdown {
                BodyFormat::Markdown
            } else {
                BodyFormat::Plain
            };
            let importance = if urgent {
                Importance::Urgent
            } else if important {
                Importance::High
            } else {
                Importance::Normal
            };
            let conn = open_optional_archive()?;
            let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let res = live.send_message(
                archive,
                &principal,
                SendMessageRequest {
                    target,
                    text,
                    format,
                    reply_to,
                    quote,
                    subject,
                    importance,
                    mentions: mention,
                    images,
                    files,
                    client_message_id,
                    idempotency_key,
                    send_at: at,
                    dry_run: write.is_dry_run(),
                },
            )?;
            if write.json {
                fmt::print_json(&res);
                return Ok(0);
            }
            if res["dryRun"].as_bool().unwrap_or(false) {
                let status = if res["restricted"].as_bool().unwrap_or(true) {
                    format!("RESTRICTED (set {}=1 to enable)", policy::ENABLE_WRITES_ENV)
                } else {
                    "enabled".to_string()
                };
                let allow = if res["allowed"].as_bool().unwrap_or(true) {
                    ""
                } else {
                    "  [BLOCKED by TEAMS_CLI_WRITE_ALLOWLIST]"
                };
                println!("[dry run; live writes are {status}]{allow}");
                println!(
                    "  To:      {}  ({}, {})",
                    res["chatName"].as_str().unwrap_or(""),
                    res["chatKind"].as_str().unwrap_or(""),
                    res["conversationId"].as_str().unwrap_or("")
                );
                if let Some(rt) = res["replyTo"].as_str() {
                    println!("  Reply:   thread {rt}");
                }
                if let Some(q) = res["quoteMessageId"].as_str() {
                    println!("  Quote:   message {q}");
                }
                if let Some(s) = res["subject"].as_str() {
                    println!("  Subject: {s}");
                }
                if let Some(imp) = res["importance"].as_str() {
                    println!("  Level:   {imp}");
                }
                if let Some(ms) = res["mentions"].as_array().filter(|a| !a.is_empty()) {
                    let names: Vec<&str> = ms.iter().filter_map(|m| m["name"].as_str()).collect();
                    println!("  Mention: {}", names.join(", "));
                }
                if let Some(imgs) = res["images"].as_array().filter(|a| !a.is_empty()) {
                    let names: Vec<&str> = imgs.iter().filter_map(|i| i["name"].as_str()).collect();
                    println!("  Images:  {}", names.join(", "));
                }
                if let Some(fs) = res["files"].as_array().filter(|a| !a.is_empty()) {
                    let names: Vec<&str> = fs.iter().filter_map(|f| f["name"].as_str()).collect();
                    println!("  Files:   {}", names.join(", "));
                    if !crate::live::graph_auth::is_authenticated() {
                        println!("  Auth:    not signed in - run `teams auth login` before sending files");
                    }
                }
                if let Some(at) = res["scheduledAt"].as_str() {
                    println!("  Send at: {at}");
                }
                println!("  Text:    {}", res["text"].as_str().unwrap_or(""));
                println!(
                    "Nothing was sent. Re-run with {}=1 and --yes to {}.",
                    policy::ENABLE_WRITES_ENV,
                    if res["scheduled"].as_bool().unwrap_or(false) {
                        "schedule"
                    } else {
                        "send"
                    }
                );
                return Ok(0);
            }
            if res["scheduled"].as_bool().unwrap_or(false) {
                println!(
                    "Scheduled message {} for {} in {} ({}).",
                    res["draftId"].as_str().or(res["messageId"].as_str()).unwrap_or("?"),
                    res["scheduledAt"].as_str().unwrap_or("?"),
                    res["chatName"].as_str().unwrap_or(""),
                    res["conversationId"].as_str().unwrap_or("")
                );
            } else {
                println!(
                    "Sent message {} to {} ({}).",
                    res["messageId"].as_str().unwrap_or("?"),
                    res["chatName"].as_str().unwrap_or(""),
                    res["conversationId"].as_str().unwrap_or("")
                );
            }
            Ok(0)
        }
        MessageAction::Edit {
            message,
            text,
            chat,
            stdin,
            markdown,
            html,
            write,
        } => {
            let body = read_text_arg(text, stdin)?;
            let format = if html {
                BodyFormat::Html
            } else if markdown {
                BodyFormat::Markdown
            } else {
                BodyFormat::Plain
            };
            let conn = open_optional_archive()?;
            let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let res = live.edit_message(
                archive,
                &principal,
                EditMessageRequest {
                    chat,
                    message_id: message,
                    text: body,
                    format,
                    dry_run: write.is_dry_run(),
                },
            )?;
            if write.json {
                fmt::print_json(&res);
                return Ok(0);
            }
            if res["dryRun"].as_bool().unwrap_or(false) {
                println!(
                    "[dry run] Would edit message {} in {}.",
                    res["messageId"].as_str().unwrap_or(""),
                    res["chatName"].as_str().unwrap_or("")
                );
                println!("Re-run with {}=1 and --yes to execute.", policy::ENABLE_WRITES_ENV);
                return Ok(0);
            }
            println!(
                "Edited message {} in {} ({}).",
                res["messageId"].as_str().unwrap_or(""),
                res["chatName"].as_str().unwrap_or(""),
                res["conversationId"].as_str().unwrap_or("")
            );
            Ok(0)
        }
        MessageAction::Delete { message, chat, write } => {
            let conn = open_optional_archive()?;
            let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let res = live.delete_message(
                archive,
                &principal,
                MessageActionRequest {
                    chat,
                    message_id: message,
                    dry_run: write.is_dry_run(),
                },
            )?;
            if write.json {
                fmt::print_json(&res);
                return Ok(0);
            }
            if res["dryRun"].as_bool().unwrap_or(false) {
                println!(
                    "[dry run] Would delete message {} in {}.",
                    res["messageId"].as_str().unwrap_or(""),
                    res["chatName"].as_str().unwrap_or("")
                );
                println!("Re-run with {}=1 and --yes to execute.", policy::ENABLE_WRITES_ENV);
                return Ok(0);
            }
            println!(
                "Deleted message {} in {} ({}).",
                res["messageId"].as_str().unwrap_or(""),
                res["chatName"].as_str().unwrap_or(""),
                res["conversationId"].as_str().unwrap_or("")
            );
            Ok(0)
        }
        MessageAction::React {
            message,
            reaction,
            chat,
            flags,
        } => run_message_react(&live, &principal, message, reaction, chat, flags, true),
        MessageAction::Unreact {
            message,
            reaction,
            chat,
            flags,
        } => run_message_react(&live, &principal, message, reaction, chat, flags, false),
        MessageAction::Pin { message, chat, flags } => {
            run_message_toggle(&principal, message, chat, flags, ("pin", "Pinned"), |a, p, r| {
                live.pin_message(a, p, r, true)
            })
        }
        MessageAction::Unpin { message, chat, flags } => {
            run_message_toggle(&principal, message, chat, flags, ("unpin", "Unpinned"), |a, p, r| {
                live.pin_message(a, p, r, false)
            })
        }
        MessageAction::Save { message, chat, flags } => {
            run_message_toggle(&principal, message, chat, flags, ("save", "Saved"), |a, p, r| {
                live.save_message(a, p, r, true)
            })
        }
        MessageAction::Unsave { message, chat, flags } => {
            run_message_toggle(&principal, message, chat, flags, ("unsave", "Unsaved"), |a, p, r| {
                live.save_message(a, p, r, false)
            })
        }
        MessageAction::Remind {
            message,
            at,
            chat,
            flags,
        } => run_message_remind(&live, &principal, message, Some(at), chat, flags),
        MessageAction::Unremind { message, chat, flags } => {
            run_message_remind(&live, &principal, message, None, chat, flags)
        }
        MessageAction::Draft { action: da } => run_draft(&live, &principal, da),
        MessageAction::Forward {
            message,
            to_chat,
            from_chat,
            comment,
            markdown,
            idempotency_key,
            write,
        } => {
            let conn = open_optional_archive()?;
            let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let res = live.forward_message(
                archive,
                &principal,
                ForwardMessageRequest {
                    from_chat,
                    message_id: message,
                    to_chat,
                    comment: comment.unwrap_or_default(),
                    format: if markdown {
                        BodyFormat::Markdown
                    } else {
                        BodyFormat::Plain
                    },
                    idempotency_key,
                    dry_run: write.is_dry_run(),
                },
            )?;
            if write.json {
                fmt::print_json(&res);
                return Ok(0);
            }
            if res["dryRun"].as_bool().unwrap_or(false) {
                println!(
                    "[dry run] Would forward message {} to {}.",
                    res["fromMessageId"].as_str().unwrap_or(""),
                    res["toChatName"].as_str().unwrap_or("")
                );
                println!("Re-run with {}=1 and --yes to execute.", policy::ENABLE_WRITES_ENV);
                return Ok(0);
            }
            println!(
                "Forwarded message {} to {} ({}) as {}.",
                res["fromMessageId"].as_str().unwrap_or(""),
                res["toChatName"].as_str().unwrap_or(""),
                res["toConversationId"].as_str().unwrap_or(""),
                res["messageId"].as_str().unwrap_or("?")
            );
            Ok(0)
        }
    }
}

fn run_message_react(
    live: &LiveService,
    principal: &Principal,
    message: String,
    reaction: String,
    chat: Option<String>,
    flags: LightWriteArgs,
    add: bool,
) -> Result<i32, CliError> {
    let conn = open_optional_archive()?;
    let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
    let res = live.react_message(
        archive,
        principal,
        ReactMessageRequest {
            chat,
            message_id: message,
            reaction,
            add,
            dry_run: flags.dry_run,
        },
    )?;
    if flags.json {
        fmt::print_json(&res);
        return Ok(0);
    }
    let verb = if add { "Reacted" } else { "Removed reaction" };
    if res["dryRun"].as_bool().unwrap_or(false) {
        println!(
            "[dry run] Would {} '{}' on message {}.",
            if add { "add" } else { "remove" },
            res["reaction"].as_str().unwrap_or(""),
            res["messageId"].as_str().unwrap_or("")
        );
    } else {
        println!(
            "{verb} '{}' on message {} in {}.",
            res["reaction"].as_str().unwrap_or(""),
            res["messageId"].as_str().unwrap_or(""),
            res["chatName"].as_str().unwrap_or("")
        );
    }
    Ok(0)
}

fn run_message_toggle(
    principal: &Principal,
    message: String,
    chat: Option<String>,
    flags: LightWriteArgs,
    verbs: (&str, &str),
    call: impl FnOnce(ArchiveSource<'_>, &Principal, MessageActionRequest) -> Result<Value, LiveError>,
) -> Result<i32, CliError> {
    let conn = open_optional_archive()?;
    let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
    let res = call(
        archive,
        principal,
        MessageActionRequest {
            chat,
            message_id: message,
            dry_run: flags.dry_run,
        },
    )?;
    if flags.json {
        fmt::print_json(&res);
        return Ok(0);
    }
    if res["dryRun"].as_bool().unwrap_or(false) {
        println!(
            "[dry run] Would {} message {}.",
            verbs.0,
            res["messageId"].as_str().unwrap_or("")
        );
    } else {
        println!(
            "{} message {} in {}.",
            verbs.1,
            res["messageId"].as_str().unwrap_or(""),
            res["chatName"].as_str().unwrap_or("")
        );
    }
    Ok(0)
}

fn run_message_remind(
    live: &LiveService,
    principal: &Principal,
    message: String,
    remind_at: Option<String>,
    chat: Option<String>,
    flags: LightWriteArgs,
) -> Result<i32, CliError> {
    let conn = open_optional_archive()?;
    let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
    let res = live.set_reminder(
        archive,
        principal,
        ReminderRequest {
            chat,
            message_id: message,
            remind_at,
            dry_run: flags.dry_run,
        },
    )?;
    if flags.json {
        fmt::print_json(&res);
        return Ok(0);
    }
    let cleared = res["cleared"].as_bool().unwrap_or(false);
    if res["dryRun"].as_bool().unwrap_or(false) {
        if cleared {
            println!(
                "[dry run] Would clear reminder on message {}.",
                res["messageId"].as_str().unwrap_or("")
            );
        } else {
            println!(
                "[dry run] Would set reminder on message {} for {}.",
                res["messageId"].as_str().unwrap_or(""),
                res["remindAt"].as_str().unwrap_or("")
            );
        }
    } else if cleared {
        println!(
            "Cleared reminder on message {} in {}.",
            res["messageId"].as_str().unwrap_or(""),
            res["chatName"].as_str().unwrap_or("")
        );
    } else {
        println!(
            "Set reminder on message {} in {} for {}.",
            res["messageId"].as_str().unwrap_or(""),
            res["chatName"].as_str().unwrap_or(""),
            res["remindAt"].as_str().unwrap_or("")
        );
    }
    Ok(0)
}

fn run_draft(live: &LiveService, principal: &Principal, action: DraftAction) -> Result<i32, CliError> {
    match action {
        DraftAction::List {
            chat,
            scheduled,
            limit,
            json,
        } => {
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            let r = views::drafts(&conn, chat.as_deref(), scheduled, limit)?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            let items = r["drafts"].as_array().cloned().unwrap_or_default();
            for x in &items {
                let id = x["draftId"].as_str().unwrap_or("?");
                let where_s = x["chatName"].as_str().or(x["chatId"].as_str()).unwrap_or("?");
                let sched = x["scheduledAt"]
                    .as_str()
                    .map(|s| format!("  [scheduled {s}]"))
                    .unwrap_or_default();
                let preview = x["text"].as_str().unwrap_or("").replace('\n', " ");
                println!(
                    "[{}] {where_s}{sched}  (id {id})\n    {preview}",
                    short(x["updatedAtMs"].as_i64())
                );
            }
            fmt::print_more(&r, "drafts", "drafts");
            Ok(0)
        }
        DraftAction::Create {
            target,
            message,
            stdin,
            reply_to,
            subject,
            important,
            urgent,
            markdown,
            html,
            mention,
            at,
            idempotency_key,
            write,
        } => {
            let text = read_text_arg(message, stdin)?;
            let format = if html {
                BodyFormat::Html
            } else if markdown {
                BodyFormat::Markdown
            } else {
                BodyFormat::Plain
            };
            let importance = if urgent {
                Importance::Urgent
            } else if important {
                Importance::High
            } else {
                Importance::Normal
            };
            let dry_run = if at.is_some() {
                write.is_dry_run()
            } else {
                write.dry_run
            };
            let conn = open_optional_archive()?;
            let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let res = live.save_draft(
                archive,
                principal,
                DraftRequest {
                    draft_id: None,
                    target,
                    text,
                    format,
                    reply_to,
                    subject,
                    importance,
                    mentions: mention,
                    send_at: at,
                    idempotency_key,
                    dry_run,
                },
            )?;
            if write.json {
                fmt::print_json(&res);
                return Ok(0);
            }
            if res["dryRun"].as_bool().unwrap_or(false) {
                if let Some(s) = res["scheduledAt"].as_str() {
                    println!(
                        "[dry run] Would schedule message in {} for {s}.",
                        res["chatName"].as_str().unwrap_or("")
                    );
                    println!("Re-run with {}=1 and --yes to schedule.", policy::ENABLE_WRITES_ENV);
                } else {
                    println!(
                        "[dry run] Would save draft in {}.",
                        res["chatName"].as_str().unwrap_or("")
                    );
                }
                return Ok(0);
            }
            if let Some(s) = res["scheduledAt"].as_str() {
                println!(
                    "Scheduled draft {} for {} in {}.",
                    res["draftId"].as_str().unwrap_or("?"),
                    s,
                    res["chatName"].as_str().unwrap_or("")
                );
            } else {
                println!(
                    "Saved draft {} in {}.",
                    res["draftId"].as_str().unwrap_or("?"),
                    res["chatName"].as_str().unwrap_or("")
                );
            }
            Ok(0)
        }
        DraftAction::Update {
            draft_id,
            target,
            message,
            stdin,
            reply_to,
            subject,
            important,
            urgent,
            markdown,
            html,
            mention,
            at,
            write,
        } => {
            let text = read_text_arg(message, stdin)?;
            let format = if html {
                BodyFormat::Html
            } else if markdown {
                BodyFormat::Markdown
            } else {
                BodyFormat::Plain
            };
            let importance = if urgent {
                Importance::Urgent
            } else if important {
                Importance::High
            } else {
                Importance::Normal
            };
            let dry_run = if at.is_some() {
                write.is_dry_run()
            } else {
                write.dry_run
            };
            let conn = open_optional_archive()?;
            let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let res = live.save_draft(
                archive,
                principal,
                DraftRequest {
                    draft_id: Some(draft_id),
                    target,
                    text,
                    format,
                    reply_to,
                    subject,
                    importance,
                    mentions: mention,
                    send_at: at,
                    idempotency_key: None,
                    dry_run,
                },
            )?;
            if write.json {
                fmt::print_json(&res);
                return Ok(0);
            }
            if res["dryRun"].as_bool().unwrap_or(false) {
                println!(
                    "[dry run] Would update draft {} in {}.",
                    res["draftId"].as_str().unwrap_or(""),
                    res["chatName"].as_str().unwrap_or("")
                );
                if res["scheduled"].as_bool().unwrap_or(false) {
                    println!("Re-run with {}=1 and --yes to schedule.", policy::ENABLE_WRITES_ENV);
                }
                return Ok(0);
            }
            println!(
                "Updated draft {} in {}.",
                res["draftId"].as_str().unwrap_or("?"),
                res["chatName"].as_str().unwrap_or("")
            );
            Ok(0)
        }
        DraftAction::Delete { draft_id, flags } => {
            let conn = open_optional_archive()?;
            let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let res = live.delete_draft(
                archive,
                principal,
                DeleteDraftRequest {
                    draft_id,
                    dry_run: flags.dry_run,
                },
            )?;
            if flags.json {
                fmt::print_json(&res);
                return Ok(0);
            }
            if res["dryRun"].as_bool().unwrap_or(false) {
                println!(
                    "[dry run] Would delete draft {}.",
                    res["draftId"].as_str().unwrap_or("")
                );
            } else {
                println!("Deleted draft {}.", res["draftId"].as_str().unwrap_or(""));
            }
            Ok(0)
        }
    }
}

fn run_file(action: FileAction) -> Result<i32, CliError> {
    match action {
        FileAction::List {
            query,
            grep,
            mut chat,
            kind,
            file_type,
            time,
            sender,
            limit,
            sync: do_sync,
            json,
        } => {
            maybe_sync_before_read(do_sync)?;
            let conn = api::open_archive_readonly()?;
            api::require_data(&conn)?;
            let mut q = query.join(" ");
            if q.trim().is_empty()
                && let Some(g) = grep
            {
                q = g;
            }
            if chat.is_none() && identity::looks_like_conversation_id(&q) {
                if !json {
                    eprintln!("# treating {} as --chat", Quoted(q.trim()));
                }
                chat = Some(q.trim().to_string());
                q.clear();
            }
            let q_opt = if q.trim().is_empty() { None } else { Some(q.as_str()) };
            let r = api::attachments(
                &conn,
                q_opt,
                chat.as_deref(),
                sender.as_deref(),
                kind.as_deref(),
                file_type.as_deref(),
                time.since.as_deref(),
                time.until.as_deref(),
                limit,
            )?;
            if json {
                fmt::print_json(&r);
                return Ok(0);
            }
            let atts = r["attachments"].as_array().cloned().unwrap_or_default();
            for x in &atts {
                let where_s = x["chatName"].as_str().or(x["chatId"].as_str()).unwrap_or("?");
                let k = x["kind"].as_str().unwrap_or("");
                let u = x["url"].as_str().unwrap_or("");
                let n = x["name"].as_str().unwrap_or("");
                let mid = x["messageId"].as_str().unwrap_or("");
                let mid_tag = if mid.is_empty() {
                    String::new()
                } else {
                    format!("  [msg:{mid}]")
                };
                let name = if k == "image" || n == u || n.is_empty() {
                    String::new()
                } else {
                    format!("{n}  ")
                };
                let gone = if x["messageDeleted"].as_bool().unwrap_or(false) {
                    "  (message deleted)"
                } else {
                    ""
                };
                println!(
                    "[{}] {}  @ {where_s}{mid_tag}{gone}\n    [{k}] {name}{u}",
                    short(x["timeMs"].as_i64()),
                    x["sender"].as_str().filter(|s| !s.is_empty()).unwrap_or("?")
                );
                if let Some(lp) = x["localPath"].as_str() {
                    println!("    [local] {lp}");
                }
            }
            let hint = if r["truncated"].as_bool().unwrap_or(false) {
                " (use --limit 0 for all)"
            } else {
                ""
            };
            println!("\n# {} of {} files in the archive{hint}", atts.len(), r["matched"]);
            fmt::note_empty_archive_result(&r);
            fmt::note_senders(r.get("senders"), sender.as_deref());
            Ok(0)
        }
        FileAction::Fetch {
            target,
            chat,
            message,
            index,
            all,
            out,
            force_download,
            graph,
            dry_run,
            max_bytes,
            json,
        } => {
            if target.is_empty() && message.is_none() {
                return Err(CliError::Api(api::ApiError::bad(
                    "bad_param",
                    "Provide a URL, message id, filename query, or --message MSG_ID.",
                )));
            }
            let is_direct_target = |t: &str| {
                let l = t.trim().to_ascii_lowercase();
                l.starts_with("https://")
                    || l.starts_with("http://")
                    || l.starts_with("19:")
                    || l.starts_with("48:")
                    || (!l.is_empty() && l.chars().all(|c| c.is_ascii_digit()))
            };
            let multi_targets = target.len() > 1 && message.is_none() && target.iter().all(|t| is_direct_target(t));
            let target_list: Vec<Option<String>> = if multi_targets {
                target.iter().map(|t| Some(t.trim().to_string())).collect()
            } else {
                let joined = target.join(" ");
                let t_opt = (!joined.trim().is_empty()).then(|| joined.trim().to_string());
                vec![t_opt]
            };

            let all_urls = message.is_none()
                && chat.is_none()
                && target_list.iter().all(|t| {
                    t.as_deref()
                        .map(|s| {
                            let l = s.to_ascii_lowercase();
                            l.starts_with("https://") || l.starts_with("http://")
                        })
                        .unwrap_or(false)
                });
            let conn = if all_urls {
                open_optional_archive()?
            } else {
                let c = api::open_archive_readonly()?;
                api::require_data(&c)?;
                Some(c)
            };

            let effective_out = if target_list.len() > 1 {
                out.as_deref().map(|s| {
                    if s.ends_with('/') {
                        s.to_string()
                    } else {
                        format!("{s}/")
                    }
                })
            } else {
                out.clone()
            };

            let mut results = Vec::new();
            for t_opt in target_list {
                let batch = fetch::fetch_with_options(
                    conn.as_ref(),
                    t_opt.as_deref(),
                    chat.as_deref(),
                    message.as_deref(),
                    index,
                    all,
                    fetch::FetchOptions {
                        out: effective_out.as_deref(),
                        force_download,
                        max_bytes,
                        dry_run,
                        graph,
                    },
                )
                .map_err(|e| CliError::Runtime(e.to_string()))?;
                results.extend(batch);
            }

            if json {
                if results.len() == 1 && !all && !multi_targets {
                    fmt::print_json(&results[0]);
                } else {
                    fmt::print_json(&json!({ "files": results, "count": results.len() }));
                }
                return Ok(0);
            }
            for res in &results {
                let pfx = if res["dryRun"].as_bool().unwrap_or(false) {
                    "[dry-run] "
                } else {
                    ""
                };
                let sz = res
                    .get("sizeBytes")
                    .and_then(Value::as_u64)
                    .map(|n| format!("{n} bytes"))
                    .unwrap_or_else(|| "unknown size".to_string());
                println!(
                    "{pfx}{}  ({sz}, {}, {})",
                    res["path"].as_str().unwrap_or(""),
                    res["contentType"].as_str().unwrap_or(""),
                    res["source"].as_str().unwrap_or("")
                );
                if dry_run
                    && max_bytes > 0
                    && (res["source"] == "download" || effective_out.is_some())
                    && let Some(size) = res["sizeBytes"].as_u64().filter(|&size| size > max_bytes)
                {
                    eprintln!(
                        "# Exceeds the {max_bytes}-byte limit. If expected, rerun without --dry-run and with --max-bytes {size}."
                    );
                }
            }
            Ok(0)
        }
    }
}

fn print_self_presence(res: &Value) {
    let avail = res["availability"].as_str().unwrap_or("Unknown");
    let act = res["activity"].as_str().unwrap_or("Unknown");
    let forced_suffix = match res.get("forcedAvailability").and_then(Value::as_object) {
        Some(fa) => match fa.get("expiry").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(exp) => format!(" [forced until {exp}]"),
            None => " [forced]".to_string(),
        },
        None => String::new(),
    };
    println!("{avail} ({act}){forced_suffix}");
    if res["isOutOfOffice"].as_bool().unwrap_or(false) {
        println!("Out of office: active");
    }
    if let Some(sm) = res.get("statusMessage").and_then(Value::as_object)
        && let Some(msg) = sm.get("message").and_then(Value::as_str).filter(|s| !s.is_empty())
    {
        match sm.get("expiry").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(exp) => println!("Status message: {} (expires {exp})", Quoted(msg)),
            None => println!("Status message: {}", Quoted(msg)),
        }
    }
    if let Some(wl) = res.get("workLocation").and_then(Value::as_object)
        && let Some(loc) = wl.get("location").and_then(Value::as_str).filter(|s| !s.is_empty())
    {
        match wl.get("expiry").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(exp) => println!("Work location: {loc} (expires {exp})"),
            None => println!("Work location: {loc}"),
        }
    }
}

fn expiry_suffix(res: &Value) -> String {
    match res["expiresAt"].as_str().filter(|s| !s.is_empty()) {
        Some(exp) => format!(" (expires {exp})"),
        None => String::new(),
    }
}

fn print_ooo_status(res: &Value) {
    let status = res["status"].as_str().unwrap_or("disabled");
    println!("Out of office: {status}");
    if status == "scheduled" {
        let start = res["scheduledStartDateTime"]["dateTime"].as_str().unwrap_or("?");
        let start_tz = res["scheduledStartDateTime"]["timeZone"].as_str().unwrap_or("UTC");
        let end = res["scheduledEndDateTime"]["dateTime"].as_str().unwrap_or("?");
        let end_tz = res["scheduledEndDateTime"]["timeZone"].as_str().unwrap_or("UTC");
        println!("Schedule: {start} ({start_tz}) -> {end} ({end_tz})");
    }
    if status != "disabled" {
        let audience = res["externalAudience"].as_str().unwrap_or("none");
        println!("External audience: {audience}");
        if let Some(msg) = res["internalMessage"].as_str().filter(|s| !s.is_empty()) {
            println!("Internal reply: {}", Quoted(msg));
        }
        if audience != "none"
            && let Some(ext) = res["externalMessage"].as_str().filter(|s| !s.is_empty())
            && res["internalMessage"].as_str() != Some(ext)
        {
            println!("External reply: {}", Quoted(ext));
        }
    }
}

fn run_presence(action: Option<PresenceAction>, top_json: bool) -> Result<i32, CliError> {
    let live = LiveService::default();
    let principal = Principal::cli();
    match action {
        None => {
            let res = live.get_presence(ArchiveSource::None, &principal, &[])?;
            if top_json {
                fmt::print_json(&res);
            } else {
                print_self_presence(&res);
            }
            Ok(0)
        }
        Some(PresenceAction::Get { person, json }) => {
            let conn = open_optional_archive()?;
            let archive = conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let res = live.get_presence(archive, &principal, &person)?;
            if json || top_json {
                fmt::print_json(&res);
                return Ok(0);
            }
            if res["self"].as_bool().unwrap_or(false) {
                print_self_presence(&res);
            } else {
                for p in res["presence"].as_array().into_iter().flatten() {
                    println!(
                        "{:<30}  {:<15}  ({})",
                        p["name"].as_str().unwrap_or("?"),
                        p["availability"].as_str().unwrap_or("Unknown"),
                        p["activity"].as_str().unwrap_or("Unknown")
                    );
                }
            }
            Ok(0)
        }
        Some(PresenceAction::Set {
            availability,
            expires,
            flags,
        }) => {
            let res = live.set_presence(&principal, &availability, expires.as_deref(), flags.dry_run)?;
            if flags.json || top_json {
                fmt::print_json(&res);
                return Ok(0);
            }
            let exp = expiry_suffix(&res);
            if res["dryRun"].as_bool().unwrap_or(false) {
                println!(
                    "[dry run] Would set presence to {}{exp}.",
                    res["availability"].as_str().unwrap_or("")
                );
            } else {
                println!("Presence set to {}{exp}.", res["availability"].as_str().unwrap_or(""));
            }
            Ok(0)
        }
        Some(PresenceAction::Message { action: ma }) => match ma {
            PresenceMessageAction::Set {
                message,
                expires,
                flags,
            } => {
                let text = message.join(" ");
                let res = live.set_status_message(&principal, Some(&text), false, expires.as_deref(), flags.dry_run)?;
                if flags.json || top_json {
                    fmt::print_json(&res);
                    return Ok(0);
                }
                let exp = expiry_suffix(&res);
                if res["dryRun"].as_bool().unwrap_or(false) {
                    println!("[dry run] Would set status message to {}{exp}.", Quoted(&text));
                } else {
                    println!("Status message set to {}{exp}.", Quoted(&text));
                }
                Ok(0)
            }
            PresenceMessageAction::Clear { flags } => {
                let res = live.set_status_message(&principal, None, true, None, flags.dry_run)?;
                if flags.json || top_json {
                    fmt::print_json(&res);
                    return Ok(0);
                }
                if res["dryRun"].as_bool().unwrap_or(false) {
                    println!("[dry run] Would clear status message.");
                } else {
                    println!("Cleared status message.");
                }
                Ok(0)
            }
        },
        Some(PresenceAction::Location {
            location,
            expires,
            flags,
        }) => {
            let res = live.set_work_location(&principal, &location, expires.as_deref(), flags.dry_run)?;
            if flags.json || top_json {
                fmt::print_json(&res);
                return Ok(0);
            }
            let exp = expiry_suffix(&res);
            if res["dryRun"].as_bool().unwrap_or(false) {
                println!(
                    "[dry run] Would set work location to {}{exp}.",
                    res["location"].as_str().unwrap_or("")
                );
            } else {
                println!("Work location set to {}{exp}.", res["location"].as_str().unwrap_or(""));
            }
            Ok(0)
        }
        Some(PresenceAction::Ooo { action: oa, json }) => match oa {
            None => {
                let res = live.get_out_of_office(&principal)?;
                if json || top_json {
                    fmt::print_json(&res);
                } else {
                    print_ooo_status(&res);
                }
                Ok(0)
            }
            Some(PresenceOooAction::Get { json: sub_json }) => {
                let res = live.get_out_of_office(&principal)?;
                if sub_json || json || top_json {
                    fmt::print_json(&res);
                } else {
                    print_ooo_status(&res);
                }
                Ok(0)
            }
            Some(PresenceOooAction::Set {
                message,
                external,
                audience,
                start,
                end,
                expires,
                flags,
            }) => {
                let text = message.join(" ");
                let res = live.set_out_of_office(
                    &principal,
                    crate::live::service::presence::OutOfOfficeRequest {
                        message: Some(text.clone()),
                        external_message: external,
                        external_audience: audience,
                        start,
                        end,
                        expires,
                        clear: false,
                        dry_run: flags.dry_run,
                    },
                )?;
                if flags.json || json || top_json {
                    fmt::print_json(&res);
                    return Ok(0);
                }
                let mode = res["status"].as_str().unwrap_or("alwaysEnabled");
                let sched = match (res["scheduledStart"].as_str(), res["scheduledEnd"].as_str()) {
                    (Some(s), Some(e)) => format!(" {s} -> {e}"),
                    _ => String::new(),
                };
                let aud = res["externalAudience"].as_str().unwrap_or("all");
                if res["dryRun"].as_bool().unwrap_or(false) {
                    println!(
                        "[dry run] Would enable out-of-office ({mode}{sched}, externalAudience={aud}): {}.",
                        Quoted(&text)
                    );
                } else {
                    println!(
                        "Out-of-office enabled ({mode}{sched}, externalAudience={aud}): {}.",
                        Quoted(&text)
                    );
                }
                Ok(0)
            }
            Some(PresenceOooAction::Off { flags }) => {
                let res = live.set_out_of_office(
                    &principal,
                    crate::live::service::presence::OutOfOfficeRequest {
                        clear: true,
                        dry_run: flags.dry_run,
                        ..Default::default()
                    },
                )?;
                if flags.json || json || top_json {
                    fmt::print_json(&res);
                    return Ok(0);
                }
                if res["dryRun"].as_bool().unwrap_or(false) {
                    println!("[dry run] Would disable out-of-office automatic replies.");
                } else {
                    println!("Out-of-office automatic replies disabled.");
                }
                Ok(0)
            }
        },
    }
}

fn run_archive(action: ArchiveAction) -> Result<i32, CliError> {
    match action {
        ArchiveAction::Verify { file, no_backups, json } => {
            let target = file.as_deref().map(paths::expanduser);
            let res = backups::verify_archive(None, target.as_deref(), !no_backups);
            let ok = res["ok"].as_bool().unwrap_or(false);
            if json {
                fmt::print_json(&res);
                return Ok(if ok { 0 } else { 1 });
            }
            let label = res["target"].as_str().or(res["archive"].as_str()).unwrap_or("");
            println!("{}  {label}", if ok { "OK" } else { "FAILED" });
            if let Some(ch) = res["checks"].as_object() {
                for (k, v) in ch {
                    let s = if let Some(b) = v.as_bool() {
                        if b { "ok".to_string() } else { "FAILED".to_string() }
                    } else if let Some(rows) = v.get("rows").and_then(|x| x.as_u64()) {
                        let bad = v.get("bad").and_then(|x| x.as_u64()).unwrap_or(0);
                        if bad > 0 {
                            format!("{rows} versions decode, {bad} do not")
                        } else {
                            format!("{rows} versions decode")
                        }
                    } else {
                        v.to_string()
                    };
                    println!("  {k:<24} {s}");
                }
            }
            if let Some(bks) = res["backups"].as_array().filter(|b| !b.is_empty()) {
                let good = bks.iter().filter(|b| b["ok"].as_bool().unwrap_or(false)).count();
                println!("  backups                  {good} of {} pass quick_check", bks.len());
            }
            for e in res["errors"].as_array().into_iter().flatten() {
                if let Some(s) = e.as_str() {
                    eprintln!("! {s}");
                }
            }
            Ok(if ok { 0 } else { 1 })
        }
        ArchiveAction::Restore {
            backup,
            yes,
            no_safety_backup,
            json,
        } => {
            let bpath = paths::expanduser(&backup);
            if yes {
                let name = bpath.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !bpath.is_file() {
                    return Err(CliError::Runtime(format!(
                        "{} failed verification: file does not exist",
                        bpath.display()
                    )));
                }
                if !(name.ends_with(".sqlite3") || name.ends_with(".sqlite3.xz")) {
                    return Err(CliError::Runtime(format!(
                        "{} failed verification: not a .sqlite3 or .sqlite3.xz backup",
                        bpath.display()
                    )));
                }
                return restore_now(&bpath, no_safety_backup, json);
            }
            let check = backups::verify_archive(None, Some(&bpath), false);
            if !check["ok"].as_bool().unwrap_or(false) {
                let errs: Vec<&str> = check["errors"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(3)
                    .filter_map(|v| v.as_str())
                    .collect();
                return Err(CliError::Runtime(format!(
                    "{} failed verification: {}",
                    bpath.display(),
                    errs.join("; ")
                )));
            }
            let dest = paths::archive_path().to_string_lossy().into_owned();
            if json {
                fmt::print_json(&json!({
                    "dryRun": true,
                    "backup": bpath.to_string_lossy(),
                    "verified": true,
                    "archive": dest,
                }));
                return Ok(0);
            }
            println!("Backup {} verified OK.", bpath.display());
            println!("Restoring will:");
            println!("  1. stop the background daemon, if it is running");
            if !no_safety_backup {
                println!(
                    "  2. save a permanent safety backup of the current archive in {}",
                    paths::backups_dir().display()
                );
            }
            println!(
                "  {}. replace {dest} with the backup, then restart the daemon",
                if !no_safety_backup { 3 } else { 2 }
            );
            println!("Nothing has changed yet. Re-run with --yes to proceed.");
            Ok(0)
        }
        ArchiveAction::Backup { out } => {
            let conn = archive::connect(None)?;
            let dest = if let Some(o) = out {
                backups::backup(&conn, &paths::expanduser(&o))?
            } else {
                let _lock = sync::acquire_sync_lock(120.0).map_err(|e| CliError::Runtime(e.to_string()))?;
                backups::backup_if_due(&conn, 0.0)?.ok_or_else(|| CliError::Runtime("Backup skipped".to_string()))?
            };
            println!("Backup written: {}", dest.display());
            Ok(0)
        }
        ArchiveAction::Reindex => {
            let _lock = sync::acquire_sync_lock(120.0).map_err(|e| CliError::Runtime(e.to_string()))?;
            let conn = archive::connect(None)?;
            let n = archive::rerender(&conn, true)?;
            println!("Re-rendered {n} messages from stored HTML.");
            Ok(0)
        }
        ArchiveAction::RepairPeople { json } => {
            let _lock = sync::acquire_sync_lock(120.0).map_err(|e| CliError::Runtime(e.to_string()))?;
            let conn = archive::connect(None)?;
            let stats = archive::repair_people(&conn)?;
            if json {
                fmt::print_json(&stats.to_json());
                return Ok(0);
            }
            println!(
                "Repaired {} people ({} marked former), {} messages, {} chats ({} re-rendered).",
                stats.people_repaired,
                stats.people_marked_departed,
                stats.messages_repaired,
                stats.conversations_repaired,
                stats.rerendered,
            );
            Ok(0)
        }
        ArchiveAction::Migrations { json } => {
            let conn = api::open_archive_readonly()?;
            let current: i64 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .map_err(|e| CliError::Runtime(e.to_string()))?;
            let applied = migrations::history(&conn)?;
            let pending = migrations::pending(&conn)?;
            if json {
                fmt::print_json(&json!({
                    "currentVersion": current,
                    "targetVersion": archive::SCHEMA_VERSION,
                    "applied": applied.iter().map(|m| json!({
                        "version": m.version,
                        "name": m.name,
                        "appliedAt": iso((m.applied_at != 0).then_some(m.applied_at)),
                        "appliedAtMs": m.applied_at,
                        "appVersion": m.app_version,
                        "durationMs": m.duration_ms,
                    })).collect::<Vec<_>>(),
                    "pending": pending.iter().map(|m| json!({
                        "version": m.version,
                        "name": m.name,
                        "description": m.description,
                    })).collect::<Vec<_>>(),
                }));
                return Ok(0);
            }
            println!("Schema version: v{current} (target v{})", archive::SCHEMA_VERSION);
            for m in &applied {
                let when = if m.applied_at == 0 {
                    "backfill".to_string()
                } else {
                    short(Some(m.applied_at))
                };
                println!(
                    "  v{:<3} {:<44} {:<16} app={} ({}ms)",
                    m.version, m.name, when, m.app_version, m.duration_ms
                );
            }
            if !pending.is_empty() {
                println!("\nPending:");
                for m in &pending {
                    println!("  v{:<3} {:<44} {}", m.version, m.name, m.description);
                }
            }
            Ok(0)
        }
    }
}

fn run_daemon(action: DaemonAction) -> Result<i32, CliError> {
    match action {
        DaemonAction::Install {
            interval,
            port,
            allow_writes,
        } => {
            if allow_writes {
                session::preflight_keychain().map_err(CliError::Runtime)?;
            }
            let path = launchd::install(interval, port, allow_writes).map_err(CliError::Runtime)?;
            println!(
                "Installed {}\nThe daemon checks for updates every {} and serves http://127.0.0.1:{} (writes={allow_writes})",
                path.display(),
                interval_label(interval),
                port.unwrap_or_else(paths::port)
            );
            println!("Logs: {}", paths::log_dir().display());
            Ok(0)
        }
        DaemonAction::Uninstall => {
            println!(
                "{}",
                if launchd::uninstall() {
                    "Removed."
                } else {
                    "Not installed."
                }
            );
            Ok(0)
        }
        DaemonAction::Restart => {
            let path = launchd::restart().map_err(CliError::Runtime)?;
            println!("Restarted {}.", path.display());
            Ok(0)
        }
        DaemonAction::Status => {
            fmt::print_json(&launchd::status());
            Ok(0)
        }
        DaemonAction::Logs { lines, follow } => {
            let log_path = paths::log_dir().join("daemon.log");
            tail_daemon_log(&log_path, lines, follow).map_err(CliError::Runtime)?;
            Ok(0)
        }
        DaemonAction::Run {
            port,
            interval,
            no_sync,
            allow_writes,
            log_stderr,
        } => {
            daemon::serve(port, interval, !no_sync, allow_writes, !log_stderr).map_err(CliError::Runtime)?;
            Ok(0)
        }
    }
}

fn run_auth(action: AuthAction, parent_json: bool) -> Result<i32, CliError> {
    match action {
        AuthAction::Login {
            device_code,
            tenant,
            client_id,
            scope,
            json,
        } => {
            let json = json || parent_json;
            crate::live::graph_auth::validate_login_params(tenant.as_deref(), client_id.as_deref(), scope.as_deref())
                .map_err(|e| CliError::Api(api::ApiError::bad("bad_param", e)))?;
            let st =
                crate::live::graph_auth::login(device_code, tenant.as_deref(), client_id.as_deref(), scope.as_deref())
                    .map_err(CliError::Runtime)?;
            if json {
                fmt::print_json(&st);
            } else {
                let acct = st["account"].as_str().unwrap_or("unknown account");
                let storage = st["storage"].as_str().unwrap_or("keychain");
                println!("Signed in to Microsoft Graph as {acct} (stored in {storage}).");
                if let Some(exp) = st["expiresAt"].as_str() {
                    println!("Access token expires {exp} (refreshes automatically).");
                }
            }
            Ok(0)
        }
        AuthAction::Status { json } => {
            let json = json || parent_json;
            let st = crate::live::graph_auth::status();
            if json {
                fmt::print_json(&st);
            } else if st["authenticated"].as_bool().unwrap_or(false) {
                let acct = st["account"].as_str().unwrap_or("signed in");
                let tenant = st["tenant"].as_str().unwrap_or("");
                let exp = st["expiresAt"].as_str().unwrap_or("unknown");
                let storage = st["storage"].as_str().unwrap_or("keychain");
                println!("Microsoft Graph: signed in as {acct} (tenant: {tenant}, storage: {storage})");
                println!("Access token expires: {exp} (refreshes automatically)");
                if let Some(scopes) = st["scopes"].as_array() {
                    let list: Vec<&str> = scopes.iter().filter_map(Value::as_str).collect();
                    println!("Scopes: {}", list.join(" "));
                }
                if st["sharedFilesAccess"].as_bool() == Some(false) {
                    println!(
                        "Note: Current token only covers your own OneDrive (missing Files.ReadWrite.All). \
                         Run `teams auth login` once to enable shared OneDrive/SharePoint downloads."
                    );
                }
            } else {
                println!("Microsoft Graph: not signed in");
                if let Some(err) = st["error"].as_str() {
                    println!("Error: {err}");
                }
                println!("Run `teams auth login` once to enable Graph file uploads and downloads.");
            }
            Ok(0)
        }
        AuthAction::Logout { json } => {
            let json = json || parent_json;
            let removed = crate::live::graph_auth::logout().map_err(CliError::Runtime)?;
            if json {
                fmt::print_json(&json!({"ok": true, "removed": removed}));
            } else if removed {
                println!("Removed Microsoft Graph sign-in token.");
            } else {
                println!("Microsoft Graph was not signed in.");
            }
            Ok(0)
        }
    }
}

fn run_token(action: TokenAction) -> Result<i32, CliError> {
    match action {
        TokenAction::Create {
            name,
            scope,
            chats,
            expires,
            json,
        } => {
            let mut parsed_scopes = Vec::new();
            for s in &scope {
                let parsed = Scope::parse(s).map_err(|e| CliError::Api(api::ApiError::bad("bad_param", e)))?;
                parsed_scopes.push(parsed);
            }
            if parsed_scopes.is_empty() {
                parsed_scopes.push(Scope::Read);
            }
            let allow_chats = if chats.is_empty() {
                None
            } else {
                if !parsed_scopes.iter().any(Scope::is_chat_targeted) {
                    return Err(CliError::Api(api::ApiError::bad(
                        "bad_param",
                        "`--chats` restricts live chat actions (`send`, `modify`, `react`, `mark-read`, `chat:manage`); archive reads are not chat-filtered.",
                    )));
                }
                let conn = open_optional_archive()?;
                let mut ids = Vec::with_capacity(chats.len());
                for ch in &chats {
                    let (resolved, _) = resolve::resolve_chat(conn.as_ref(), ch, Strictness::Strict)
                        .map_err(|e| CliError::Live(LiveError::from(e)))?;
                    ids.push(resolved.id);
                }
                Some(ids)
            };
            let res = daemon::create_named_token(&name, expires.as_deref(), &parsed_scopes, allow_chats)
                .map_err(CliError::Runtime)?;
            if json {
                fmt::print_json(&res);
            } else {
                println!("{}", res["token"].as_str().unwrap_or(""));
                let exp = res["expiresAt"].as_str().unwrap_or("never");
                let scopes_s: Vec<&str> = res["scopes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let chats_s: Vec<&str> = res["allowChats"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let chats_note = if chats_s.is_empty() {
                    String::new()
                } else {
                    format!(", chats: {}", chats_s.join(","))
                };
                eprintln!(
                    "# Created token {} (id {}, scopes: {}{}, expires: {}). Save it now; only its SHA-256 hash is stored.",
                    Quoted(res["name"].as_str().unwrap_or("")),
                    res["id"].as_str().unwrap_or(""),
                    scopes_s.join(","),
                    chats_note,
                    exp
                );
            }
            Ok(0)
        }
        TokenAction::List { include_expired, json } => {
            let res = daemon::list_named_tokens(include_expired).map_err(CliError::Runtime)?;
            if json {
                fmt::print_json(&res);
                return Ok(0);
            }
            let tokens = res["tokens"].as_array().cloned().unwrap_or_default();
            if tokens.is_empty() {
                println!("No named tokens. Create one with `teams token create <name>`.");
                return Ok(0);
            }
            for t in &tokens {
                let exp = t["expiresAt"].as_str().unwrap_or("never");
                let state = if t["expired"].as_bool().unwrap_or(false) {
                    "expired"
                } else {
                    "active"
                };
                let scopes_s: Vec<&str> = t["scopes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let chats_s: Vec<&str> = t["allowChats"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let chats_col = if chats_s.is_empty() {
                    String::new()
                } else {
                    format!("  chats={}", chats_s.join(","))
                };
                println!(
                    "{}  {:<18}  {:<12}  {:<7}  scopes={:<24}  expires {}{}",
                    t["id"].as_str().unwrap_or(""),
                    t["name"].as_str().unwrap_or(""),
                    t["prefix"].as_str().unwrap_or(""),
                    state,
                    scopes_s.join(","),
                    exp,
                    chats_col
                );
            }
            Ok(0)
        }
        TokenAction::Revoke { target, json } => {
            let res = daemon::revoke_named_token(&target).map_err(CliError::Runtime)?;
            if json {
                fmt::print_json(&res);
            } else {
                println!(
                    "Revoked token {} (id {}).",
                    Quoted(res["name"].as_str().unwrap_or("")),
                    res["id"].as_str().unwrap_or("")
                );
            }
            Ok(0)
        }
        TokenAction::Prune { json } => {
            let res = daemon::prune_expired_tokens().map_err(CliError::Runtime)?;
            if json {
                fmt::print_json(&res);
            } else {
                println!(
                    "Pruned {} expired token(s) ({} remaining).",
                    res["pruned"], res["remaining"]
                );
            }
            Ok(0)
        }
    }
}

fn run_debug(action: DebugAction) -> Result<i32, CliError> {
    match action {
        DebugAction::Trace { mode } => {
            crate::trace::configure(&mode).map_err(|e| CliError::Runtime(format!("Cannot configure tracing: {e}")))?;
            Ok(0)
        }
        DebugAction::Records {
            source,
            key,
            since,
            all_versions,
            limit,
            json,
        } => {
            let conn = api::open_archive_readonly()?;
            match source {
                None => {
                    let r = api::record_sources(&conn)?;
                    if json {
                        fmt::print_json(&r);
                    } else if let Some(srcs) = r["sources"].as_array() {
                        for s in srcs {
                            println!(
                                "{:<58} {:>6} records {:>7} versions  last {}",
                                s["source"].as_str().unwrap_or(""),
                                s["records"].as_i64().unwrap_or(0),
                                s["versions"].as_i64().unwrap_or(0),
                                s["lastCaptured"].as_str().unwrap_or("-")
                            );
                        }
                    }
                    Ok(0)
                }
                Some(src) => {
                    let r = api::records(&conn, &src, key.as_deref(), since.as_deref(), limit, all_versions)?;
                    if let Some(recs) = r["records"].as_array() {
                        for rec in recs {
                            println!("{}", json_codec::to_string(rec));
                        }
                    }
                    Ok(0)
                }
            }
        }
        DebugAction::Stores => {
            let cache = TeamsCache::open::<fn() -> Result<(), crate::ingest::SourceError>>(None, None)
                .map_err(|e| CliError::Runtime(e.to_string()))?;
            for name in cache.database_names() {
                println!("{name}\n    {}", cache.stores(&name).join(", "));
            }
            Ok(0)
        }
        DebugAction::Dump { db, store } => {
            let mut cache = TeamsCache::open::<fn() -> Result<(), crate::ingest::SourceError>>(None, None)
                .map_err(|e| CliError::Runtime(e.to_string()))?;
            let matches: Vec<String> = cache.database_names().into_iter().filter(|n| n.contains(&db)).collect();
            let Some(first_db) = matches.first() else {
                eprintln!("No database name contains {}", Quoted(&db));
                return Ok(2);
            };
            let stores = cache.stores(first_db);
            if !stores.iter().any(|s| s == &store) {
                let avail = if stores.is_empty() {
                    "(none)".to_string()
                } else {
                    stores.join(", ")
                };
                eprintln!("No store {} in {first_db}. Stores: {avail}", Quoted(&store));
                return Ok(2);
            }
            for (k, v) in cache.raw_records_with_keys(first_db, &store) {
                println!("{}", json_codec::to_string(&json!({"key": k, "value": v})));
            }
            Ok(0)
        }
    }
}

fn restore_now(bpath: &std::path::Path, no_safety_backup: bool, json: bool) -> Result<i32, CliError> {
    let manages_default_home = std::env::var_os("TEAMS_CLI_HOME").filter(|v| !v.is_empty()).is_none();
    let was_loaded = if manages_default_home {
        let st = launchd::status();
        st["installed"].as_bool().unwrap_or(false) && st["loaded"].as_bool().unwrap_or(false)
    } else {
        false
    };
    if was_loaded && !launchd::stop(20.0) {
        return Err(CliError::Runtime(
            "Could not stop the running daemon; run `teams daemon uninstall` and retry.".to_string(),
        ));
    }
    let res_inner = (|| -> Result<Value, CliError> {
        let _lock = sync::acquire_sync_lock(120.0).map_err(|e| CliError::Runtime(e.to_string()))?;
        let r = backups::restore_backup(bpath, None, !no_safety_backup).map_err(|e| restore_error(bpath, e))?;
        Ok(r)
    })();
    let restart_err = if was_loaded { launchd::start().err() } else { None };
    let mut res = res_inner?;
    res["daemonRestarted"] = json!(was_loaded && restart_err.is_none());
    if let Some(ref re) = restart_err {
        res["daemonRestartError"] = json!(re);
    }
    if json {
        fmt::print_json(&res);
    } else {
        println!(
            "Restored {} from {}: {} messages in {} chats.",
            res["archive"].as_str().unwrap_or(""),
            res["restoredFrom"].as_str().unwrap_or(""),
            res["messages"],
            res["chats"]
        );
        println!(
            "Safety backup: {}",
            res["safetyBackup"].as_str().unwrap_or("none (nothing to keep)")
        );
        if res["daemonRestarted"].as_bool().unwrap_or(false) {
            println!("Daemon restarted.");
        }
    }
    if let Some(re) = restart_err {
        eprintln!("teams: daemon restart failed ({re}); run `teams daemon install`");
        return Ok(1);
    }
    Ok(0)
}

fn restore_error(bpath: &std::path::Path, e: archive::ArchiveError) -> CliError {
    let msg = e.to_string();
    if msg.contains("left untouched")
        || msg.contains("Could not read")
        || msg.contains("does not exist")
        || msg.contains("is not a .sqlite3")
    {
        CliError::Runtime(format!("{} failed verification: {msg}", bpath.display()))
    } else {
        CliError::Runtime(msg)
    }
}

pub fn interval_label(seconds: u64) -> String {
    if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{} min", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

fn tail_daemon_log(log_path: &std::path::Path, lines: usize, follow: bool) -> Result<(), String> {
    use std::io::{Seek, SeekFrom, Write};
    use std::os::unix::fs::MetadataExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let text = std::fs::read_to_string(log_path).map_err(|e| format!("Could not read {}: {e}", log_path.display()))?;
    let all: Vec<&str> = text.lines().collect();
    let start = if lines == 0 { 0 } else { all.len().saturating_sub(lines) };
    let mut stdout = std::io::stdout().lock();
    for line in &all[start..] {
        if writeln!(stdout, "{line}").is_err() {
            return Ok(());
        }
    }
    let _ = stdout.flush();
    if !follow {
        return Ok(());
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let _ = ctrlc::set_handler(move || {
        stop_flag.store(true, Ordering::SeqCst);
    });

    let mut pos = text.len() as u64;
    let mut ino = std::fs::metadata(log_path).map(|m| m.ino()).unwrap_or(0);
    let mut buf = Vec::new();
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(250));
        let Ok(meta) = std::fs::metadata(log_path) else {
            continue;
        };
        let cur_ino = meta.ino();
        let cur_len = meta.len();
        if cur_ino != ino || cur_len < pos {
            ino = cur_ino;
            pos = 0;
        }
        if cur_len == pos {
            continue;
        }
        let Ok(mut f) = std::fs::File::open(log_path) else {
            continue;
        };
        if f.seek(SeekFrom::Start(pos)).is_err() {
            continue;
        }
        buf.clear();
        if f.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
            pos += buf.len() as u64;
            if stdout.write_all(&buf).is_err() || stdout.flush().is_err() {
                break;
            }
        }
    }
    Ok(())
}

fn run_repl(args: ReplArgs) -> Result<i32, CliError> {
    use std::io::IsTerminal;

    let ReplArgs {
        code,
        eval,
        file,
        session,
        fresh,
        reset,
        timeout,
        out,
        full,
        types,
        dry_run,
        yes,
        raw,
        json,
    } = args;

    if types {
        print!("{}", repl::repl_types_dts());
        return Ok(0);
    }

    let session_name = session
        .as_deref()
        .map(repl::sanitize_session_name)
        .unwrap_or_else(repl::default_session_name);
    let dur = repl::parse_timeout(&timeout).map_err(|e| CliError::Api(api::ApiError::bad("bad_timeout", e)))?;

    let sources = usize::from(code.is_some()) + usize::from(eval.is_some()) + usize::from(file.is_some());
    if sources > 1 {
        return Err(CliError::Api(api::ApiError::bad(
            "bad_args",
            "Specify only one of positional code/file, -e/--eval, or -f/--file.",
        )));
    }

    let script = if let Some(inline) = eval {
        Some(inline)
    } else if let Some(path) = file {
        let expanded = paths::expanduser(&path.to_string_lossy());
        let text = fs::read_to_string(&expanded)
            .map_err(|e| CliError::Runtime(format!("Failed reading {}: {e}", expanded.display())))?;
        Some(text)
    } else if let Some(arg) = code {
        let expanded = paths::expanduser(&arg);
        let looks_like_file = !arg.contains('\n')
            && (arg.ends_with(".js")
                || arg.ends_with(".mjs")
                || arg.ends_with(".cjs")
                || arg.contains('/')
                || arg.starts_with("~/"))
            && expanded.is_file();
        if looks_like_file {
            let text = fs::read_to_string(&expanded)
                .map_err(|e| CliError::Runtime(format!("Failed reading {}: {e}", expanded.display())))?;
            Some(text)
        } else {
            Some(arg)
        }
    } else if !std::io::stdin().is_terminal() {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| CliError::Runtime(format!("Failed reading stdin: {e}")))?;
        if buf.trim().is_empty() { None } else { Some(buf) }
    } else {
        None
    };

    let Some(script) = script else {
        if reset && !fresh {
            repl::reset_session(&session_name).map_err(CliError::Runtime)?;
            if json {
                fmt::print_json(&json!({"reset": true, "session": session_name}));
            } else {
                println!("Reset REPL session '{session_name}' (preserved `state`).");
            }
            return Ok(0);
        }
        return Err(CliError::Api(api::ApiError::bad(
            "missing_code",
            "No JavaScript provided. Pass inline code, -e '<code>', -f file.js, or pipe via stdin (try: teams repl 'return help()').",
        )));
    };

    let cfg = repl::ReplConfig {
        session: session_name,
        fresh,
        reset,
        timeout: dur,
        full: full || out.is_some() || json,
        max_inline_bytes: repl::DEFAULT_MAX_INLINE_BYTES,
        allow_writes: yes,
        dry_run,
    };

    let outcome = repl::eval(&script, &cfg).map_err(CliError::Runtime)?;

    if let Some(out_path) = out {
        let expanded = paths::expanduser(&out_path.to_string_lossy());
        let val = outcome.result.clone().unwrap_or(Value::Null);
        let (bytes, kind) = repl::write_output_file(&expanded, &val).map_err(CliError::Runtime)?;
        if json {
            fmt::print_json(&json!({
                "written": expanded.display().to_string(),
                "format": kind,
                "bytes": bytes,
                "logs": outcome.logs,
                "session": outcome.session,
                "calls": outcome.calls,
                "elapsedMs": outcome.elapsed_ms,
            }));
        } else {
            if !outcome.logs.is_empty() {
                let log_only = repl::ReplOutcome {
                    result: None,
                    logs: outcome.logs.clone(),
                    spilled: None,
                    session: outcome.session.clone(),
                    calls: outcome.calls.clone(),
                    elapsed_ms: outcome.elapsed_ms,
                };
                print!(
                    "{}",
                    repl::format_text_output(&log_only, raw).map_err(CliError::Runtime)?
                );
            }
            println!("Wrote {} ({kind}, {bytes} bytes).", expanded.display());
        }
        return Ok(0);
    }

    if json {
        fmt::print_json(&json!({
            "result": outcome.result,
            "logs": outcome.logs,
            "spilled": outcome.spilled,
            "session": outcome.session,
            "calls": outcome.calls,
            "elapsedMs": outcome.elapsed_ms,
        }));
        return Ok(0);
    }

    let rendered = repl::format_text_output(&outcome, raw).map_err(CliError::Runtime)?;
    print!("{rendered}");
    Ok(0)
}

fn run_skill(action: Option<SkillAction>) -> Result<i32, CliError> {
    match action {
        None | Some(SkillAction::Get) => {
            print!("{}", skill::skill_text());
            Ok(0)
        }
        Some(SkillAction::Install {
            target,
            project,
            auto,
            copy,
            replace,
            json,
        }) => {
            let res = skill::install(&target, project, auto, copy, replace).map_err(|e| {
                if e.starts_with("Unknown skill target") || e.starts_with("Specify either") {
                    CliError::Api(api::ApiError::bad("bad_target", e))
                } else {
                    CliError::Runtime(e)
                }
            })?;
            if json {
                fmt::print_json(&res);
                return Ok(0);
            }
            for item in res["results"].as_array().into_iter().flatten() {
                let status = item["status"].as_str().unwrap_or("");
                let path = item["skillFile"].as_str().or(item["path"].as_str()).unwrap_or("");
                match status {
                    "installed" => println!("Installed teams-cli skill to {path}"),
                    "linked" => println!("Linked teams-cli skill at {path}"),
                    "skipped_unmanaged" => {
                        println!(
                            "Skipped {path} (already exists and not managed by teams-cli; pass --replace to overwrite)"
                        )
                    }
                    _ => println!("{status}: {path}"),
                }
            }
            Ok(0)
        }
        Some(SkillAction::Refresh { json }) => {
            let res = skill::refresh().map_err(CliError::Runtime)?;
            if json {
                fmt::print_json(&res);
                return Ok(0);
            }
            let items = res["results"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            if items.is_empty() {
                println!("No installed teams-cli skills recorded. Run `teams skill install --auto` first.");
                return Ok(0);
            }
            for item in items {
                println!(
                    "{}: {}",
                    item["status"].as_str().unwrap_or(""),
                    item["path"].as_str().unwrap_or("")
                );
            }
            Ok(0)
        }
        Some(SkillAction::List { json }) => {
            let res = skill::list();
            if json {
                fmt::print_json(&res);
                return Ok(0);
            }
            println!(
                "{}\t{}\t{}",
                res["name"].as_str().unwrap_or(""),
                res["version"].as_str().unwrap_or(""),
                res["description"].as_str().unwrap_or("")
            );
            for item in res["installed"].as_array().into_iter().flatten() {
                let state = if item["exists"].as_bool().unwrap_or(false) {
                    "installed"
                } else {
                    "missing"
                };
                println!("  [{state}] {}", item["path"].as_str().unwrap_or(""));
            }
            Ok(0)
        }
    }
}

pub fn docs_text() -> String {
    include_str!("docs.txt")
        .replacen("{version}", VERSION, 1)
        .replace("{port}", &paths::port().to_string())
}
