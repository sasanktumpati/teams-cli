# teams-cli

Local-first archive, sandboxed QuickJS code mode (`teams repl`), CLI, and OpenAPI 3.1 loopback HTTP API for Microsoft Teams (v2) on macOS.

Reads the Teams desktop IndexedDB/LevelDB cache into an append-only SQLite archive (`~/Library/Application Support/teams-cli/archive.sqlite3`) so messages, edits, deletions, attachments, calls, and meetings are kept permanently even after Teams evicts them — and supports live Teams actions (sending and scheduling messages with Markdown, `@mentions`, quotes, inline images, and streaming chunked OneDrive/SharePoint file uploads; drafts, reminders, reactions, edits, deletes, pins, saves, forwards, chat management, live presence, and work location) protected by explicit guardrails and scoped bearer tokens.

## Install

Requires macOS with Microsoft Teams (v2). For SharePoint/OneDrive file uploads (`teams msg send --file`) and Graph downloads (`teams file fetch`), run the optional one-time `teams auth login` (no external CLI required). See [Microsoft Graph file auth](#microsoft-graph-file-auth) for setup.

```sh
curl -fsSL https://raw.githubusercontent.com/sasanktumpati/teams-cli/master/install.sh | sh
```

Or build from source with Rust 1.95+:

```sh
cargo install --path . --force
```

Then set up the archive and background daemon:

```sh
teams sync
teams daemon install
teams doctor
```

To allow scoped live write routes on the local HTTP API, opt in explicitly:

```sh
teams daemon install --allow-writes
```

### Shell Completions

```sh
teams completions zsh  > "${fpath[1]}/_teams"
teams completions fish > ~/.config/fish/completions/teams.fish
teams completions bash > ~/.local/share/bash-completion/completions/teams
```

## Code Mode (`teams repl`) & Agent Skills

For multi-step lookups, joins, filtering, and guarded batch actions, `teams repl` runs JavaScript in an embedded sandboxed QuickJS engine directly against your local SQLite archive (sub-millisecond reads, no daemon or Node/Bun required) and live Teams/Graph APIs:

```sh
teams repl <<'EOF'
const hits = search("policy OR coherence", { since: "14d", limit: 15 }).results;
return hits.slice(0, 3).map(m => ({
  chat: m.chatName,
  from: m.sender,
  context: around(m.id, 4).messages.map(x => `${x.sender}: ${(x.text || "").slice(0, 120)}`),
}));
EOF
```

- **Persistent sessions & `$outN` spill**: top-level variables, helper functions, bound `Chat` handles (`chat("Engineering")`), and `state` persist per `--session`; outputs over 12 KB spill to `$out1`, `$out2`, ... with a compact preview (`--full` or `--out rows.json|rows.csv` to export).
- **Introspection & safety**: call `types()` / `types("Message")` / `discover("presence")` / `shape(val)` inside JS (or `teams repl --types`), output wraps in `<teams-data nonce="...">...</teams-data>` (`--raw` / `--json` to unwrap), and high-impact writes default to dry-run unless both `--yes` and `TEAMS_CLI_ENABLE_WRITES=1` are set (`--dry-run` previews all writes).

### Installing the Agent Skill

Teach Claude Code, Cursor, Codex, and OpenCode how to drive `teams repl` and `teams`:

```sh
teams skill install --auto            # Installs canonical ~/.agents/skills/teams-cli + Claude Code symlink
teams --skill                         # Prints bundled SKILL.md to stdout
```

Or via Vercel's `skills` CLI (the repo ships `skills/teams-cli/SKILL.md` + `references/repl.d.ts`):

```sh
npx skills add sasanktumpati/teams-cli -g
```

Skills installed via `teams skill install` are **automatically refreshed** whenever `teams update` or background auto-update installs a newer release.

## Usage

Run `teams docs` for the full command, scope, flag, and HTTP API reference, or `teams --skill` for the agent guide.

```sh
teams status
teams doctor
teams sync

teams inbox
teams digest --since 24h
teams watch --chat "Project"
teams mentions --unread
teams chat list --grep "project"
teams chat list --member alice@example.com
teams chat members "Project"
teams chat backfill "Project" --since 90d
teams msg list "Project" --since 7d
teams msg list --around 1795219003436 --context 10
teams msg show 1795219003436
teams msg threads "Project"
teams msg reminders
teams msg saved
teams msg pinned

teams search "launch plan" -draft --from Bob --since 30d --full
teams search '"exact phrase" OR other' --relevance
teams search budget --history
teams search --has-attachments --since 30d

teams people --grep alice
teams people alice@example.com --live
teams file list --type pdf --since 30d
teams file fetch --message 1795219003436 --all --out ~/Downloads/
teams changes --since 7d
teams calls --missed
teams meetings --since today --live
teams meetings --recaps --since 7d
teams chat export "Project" --out ~/project.md

teams msg send 48:notes "**Shipped!**" --markdown --file ./report.pdf --image ./shot.png --dry-run
teams msg send "Project" "Morning standup notes" --at 2h --dry-run
teams msg draft list
teams msg draft create "Project" "WIP release notes"
teams msg remind 48:notes/1795219003436 2h
teams msg react 48:notes/1795219003436 👍
teams msg edit 48:notes/1795219003436 "Updated copy" --dry-run
teams msg forward 1795219003436 48:notes --comment "FYI" --dry-run
teams chat new alice@example.com bob@example.com --topic "Launch" --dry-run
teams chat read "Project"
teams presence
teams presence set dnd --for 2h
teams presence message set "Heads down" --for 2h
teams presence location remote --for 4h
```

Add `--json` to commands for machine-readable output matching the HTTP API.

Exit codes: `0` ok, `1` runtime/health/auth/policy error, `2` usage/parameter error.

### Finding older attachments

`teams sync` and `--sync` read the desktop cache, which may omit older messages. A recent successful sync does not establish complete history. `teams search`, `teams file list` and `teams msg list` report local archive matches only: even `matched: 0` with `truncated: false` doesn't rule out a message in Teams.

If you know the chat, explicitly fetch history from Teams starting at or before the dates of interest, then repeat the lookup:

```sh
teams chat backfill "Project" --since 2026-01-01
teams msg list "Project" --since 2026-01-01 --until 2026-02-01
teams file list --chat "Project" --type zip --since 2026-01-01
```

If backfill reports truncation, rerun it with a larger `--max-pages` (default 20). `msg list --live` requests at most two pages. `--history` includes archived edits; it doesn't fetch older messages.

### Downloading large files

Downloads and local copies have no size limit by default. Use `--dry-run` to check the size and optionally set a per-file cap with `--max-bytes` (for example, 5 GiB):

```sh
teams file fetch --message 1795219003436 --dry-run
teams file fetch --message 1795219003436 --max-bytes 5368709120 --out ~/Downloads/
```

An explicit limit also applies while streaming if the size is unknown. Disk space checks still apply without a limit. Each network read can wait up to 60 seconds; there's no overall download deadline. If a transfer stalls, the partial file is discarded and the destination is left untouched. Check the connection and rerun the same command to restart from the beginning.

### Microsoft Graph file auth

Sign in once to enable zero-friction SharePoint/OneDrive file uploads (`teams msg send --file`) and shared-file downloads (`teams file fetch`). Uses Microsoft Teams' pre-authorized first-party client (`Files.ReadWrite.All`, `Sites.ReadWrite.All`) so no tenant admin consent is required:

```sh
teams auth login                 # Copies code to clipboard, opens browser, stores refresh token in Keychain
teams auth login --device-code   # Headless / SSH mode (prints URL + code without opening browser)
teams auth status
teams auth logout
```

Tokens refresh automatically in the background (no external `az` CLI required). Under a custom `TEAMS_CLI_HOME`, the token record is stored in private `0600` `$TEAMS_CLI_HOME/graph-auth.json` instead of macOS Keychain. Once signed in:
- `teams msg send "Project" "Report attached" --file ./report.pdf --yes` uploads to OneDrive / SharePoint via Microsoft Graph and attaches the file natively.
- `teams file fetch` automatically falls back to Microsoft Graph when a SharePoint link redirects to sign-in, or pass `--graph` explicitly to go straight to Graph.

```sh
teams file fetch --message 1795219003436 --graph --dry-run
teams file fetch --message 1795219003436 --graph --out ~/Downloads/
```

If Graph cannot resolve an archived URL, try `teams file fetch '<HTTPS sharing link>' --graph` with the file's **Copy link** URL. It checks the downloaded size before replacing the destination and keeps the short-lived download URL out of CLI output and traces.

## Local HTTP API & Scoped Tokens

The background daemon (`teams daemon install`) listens on `http://127.0.0.1:47613` (`TEAMS_CLI_PORT` to override) and checks for cache changes every 60s.

- `GET /health` and `GET /openapi.json` (OpenAPI 3.1.0, 56 paths) are unauthenticated on loopback. Run `teams openapi` to print the OpenAPI spec without starting the daemon — plugs directly into `@opencode/codemode` (`OpenAPI.fromSpec`), `@hey-api/openapi-ts`, or any OpenAPI SDK generator.
- All `/v1/*` routes require `Authorization: Bearer <token>` and reject non-loopback `Host`, `Origin`, and cross-site `Sec-Fetch-Site` headers.
- Every named token has explicit scopes (defaulting to `read` only) and an optional exact-ID chat allowlist (`--chats`) that restricts live chat write actions (archive reads are not chat-filtered).
- Live write routes under `/v1/live/*` require both `--allow-writes` on the daemon and a token carrying the exact scope (`send`, `modify`, `react`, `mark-read`, `chat:manage`, `presence:write`).

```sh
teams token create reader --expires 30d
teams token create executor --scope read,sync --expires 90d
teams token create notifier --scope read,send,react --chats "Engineering,48:notes" --expires 30d
teams token list
teams token revoke notifier
teams token prune
```

```sh
TOKEN=$(teams token create reader --expires 30d)
curl -H "Authorization: Bearer $TOKEN" http://127.0.0.1:47613/v1/status
```

An optional typed Executor wrapper lives in `executor-app/` (`executor-app/deploy.sh`).

## Operations

```sh
teams daemon status | restart | uninstall | logs [--follow] | run [--allow-writes]
teams update [--check] [--auto on|off|status]
teams archive verify | migrations | reindex | repair-people
teams archive backup --out ~/teams-backup.sqlite3.xz
teams archive restore ~/teams-backup.sqlite3.xz --yes
teams debug stores | dump | records
```

### Troubleshooting intermittent errors

Tracing is off by default. For one command, prefix it with `TEAMS_CLI_TRACE=1`. For intermittent issues, enable it across CLI invocations and the running daemon (both must be v0.5.2 or newer and use the same log directory):

```sh
teams debug trace on
teams debug trace status
# Reproduce the problem, then stop recording.
teams debug trace off
```

`status` prints the path. The default is `~/Library/Logs/teams-cli/trace.jsonl` (`$TEAMS_CLI_HOME/logs/trace.jsonl` with a custom home). Read it locally with `tail -n 50 ~/Library/Logs/teams-cli/trace.jsonl`. Turning tracing off keeps the file for review; set `TEAMS_CLI_TRACE=0` to disable tracing for a single command even when persistent tracing is on. The private log rotates at about 2 MB with one backup (`trace.jsonl.1`).

Each line records a timestamp, version, process and thread IDs, and a diagnostic event. Look for `session.load_error` versus `session.cached_error`, `session.missing`, `session.expired`, or a `live.response` / `download.response` status. `daemon.error` with `unauthorized` refers to the local API. Traces include command names, timings, error categories, retry delays and failed transfer byte counts, never arguments, raw error messages, URLs, headers, credentials, or content. Nothing is uploaded. Review the relevant lines before sharing.

### Local usage statistics

Statistics are independent of tracing and off by default. `teams stats on` records daily counts and total execution time by command, caller and outcome, without argument values. Calls are classified automatically using known agent environment markers (such as `CURSOR_AGENT`, `CLAUDECODE`, `CODEX_THREAD_ID`, `T3_THREAD_ID`) or interactive TTY detection for `human`, with non-interactive scripts recorded as `unknown`. Set `TEAMS_CLI_CALLER=agent`, `human`, or `unknown` to override explicitly; the CLI doesn't inspect parent processes.

```sh
teams stats on
TEAMS_CLI_CALLER=agent teams search "project" --json
teams stats --since 7d
teams stats --errors --json
teams stats off
```

`--since 7d` includes today and the previous six local calendar days. `--errors` counts failed calls only. Usage errors include parser failures such as unknown flags, missing arguments and unknown subcommands, plus bad input rejected after parsing. Other failures are counted separately. Background sync, migration probes, automatic update checks, shell completion requests, help/version output, trace controls and stats commands are excluded.

**Optional argument history:** `teams stats on --raw` also keeps up to 100 recent argument lists for all callers, including invalid invocations. Inspect them explicitly with `teams stats --raw` or `teams stats --errors --raw --json`. These are arguments after shell expansion, not shell source, environment variables, stdin or output. Token commands, URLs, some credential-like arguments and calls over 4 KiB are skipped for history, but this is not complete redaction. Arguments can include private messages, names, paths or secrets. Use only when needed and don't share the raw report unreviewed.

`teams stats on` returns to counts only. `teams stats off` stops collection without deleting existing data. `teams stats reset` clears both counters and history without changing the collection mode. Data stays in a separate private `stats.sqlite3` in the CLI home, outside the archive. No statistics are uploaded.

## Development

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

---

Not affiliated with, endorsed by, or sponsored by Microsoft Corporation.
