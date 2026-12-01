# fleet

A terminal dashboard for people who run many coding agents in tmux. It shows every tmux session on one screen: which
agents are working, which are waiting for an answer, which are idle, how full each context window is, and a live
preview of the selected pane, with its original colors.

It never calls a model, so watching it costs no tokens. It reads state with `tmux list-panes` and `tmux capture-pane`
and local session files. Unbound resumed Codex sessions may receive `/status` to recover their session id.

## Install

Requires tmux and a Rust toolchain.

```sh
cargo build --release
install -m 755 target/release/fleet /usr/local/bin/fleet
fleet
```

`fleet.sh` is a plain-text version of the same table that needs only bash and python3. It suits `watch -n 30 ./fleet.sh`
or a quick look over ssh. Flags: `-a` all sessions, `-w` also print the last pane lines of busy sessions, and an
optional name filter.

## Start an agent

Run from your project directory. The corresponding CLI must be installed.

```sh
fleet codex
fleet claude
fleet codexq resume
```

This creates a tmux session in the current directory and opens the agent directly. Detach (`prefix` + `d`) to return
to the dashboard; the agent keeps running. Running `fleet` alone opens the dashboard without starting an agent.

Commands starting with `codex` or `claude` are supported, including Bash and Zsh aliases/functions in `.bashrc` or
`.zshrc`. Extra arguments go to the agent. Codex commands add `--no-daemon` to keep their session files accessible;
the installed Codex CLI must support that option. New sessions receive the current terminal's environment.

`fleet --json` prints a session snapshot without opening the dashboard or sending keys.

## Keys

| Key | Action |
|---|---|
| `↑` `↓` `j` `k`, `PgUp` `PgDn`, `g` `G` | move |
| `Enter` | open the session; detach (`prefix` + `d`) to come back |
| `n` | rename the session |
| `x` | end the session, after a confirmation that needs a capital `Y` |
| `/` | filter by session name, task or last line |
| `v` | cycle the view: active in the last 24 h, waiting and working, all |
| `r` | refresh now |
| `q` | quit |

Inside tmux, `Enter` opens the session in a popup, because tmux refuses a nested attach. The dashboard will not open
or end the session it runs in.

## How state is decided

Claude Code state comes from the text on the pane, so it depends on what the agent prints. The rules were checked
against Claude Code panes.

| State | Rule |
|---|---|
| ASK | a selection dialog is on screen: an option list such as `❯ 1. Yes`, or an "Enter to select" footer |
| WORK | the newest spinner line has the live form `✻ Verb… (12s · …)` and not the finished form `✻ Verbed for 12s`, or a listed subagent's timer changed since the last refresh |
| idle | an agent pane that matches neither |
| sh | no agent in the pane |

**IDLE** is the time since the session's last model response, read from the tail of its transcript
(`~/.claude/sessions/<pid>.json` gives the session id, `~/.claude/projects/*/<id>.jsonl` the transcript). Without a
transcript it falls back to the `· done HH:MM` stamp under the last finished turn, then to tmux's activity time, which
every status-line redraw resets. A working session shows `-`. A pane parked on the agent list screen shows
`list`: that screen animates its rows and has no turn of its own.

**CACHE** is the time left before the session's prompt cache expires, counted from that last model response. Claude
Code asks for a 1-hour cache, which drops to 5 minutes once the account is in usage overage (5-hour quota at 100 %);
`cache_ttl` / `FLEET_CACHE_TTL` (seconds) overrides it. `live` means the session is working, `cold` that the cache has
expired, so the next turn rewrites the whole context at full price. Yellow under 15 minutes, red under 5.

**PLAN** is the session's task list as `done/total`, green while a task is in progress. Claude Code keeps the list
that TaskCreate and TaskUpdate maintain in `~/.claude/tasks/<sessionId>/<id>.json`. For the selected session a plan
panel at the bottom right lists the tasks in order: `✓` done, `▶` in progress (its activeForm), `○` pending, scrolled to
keep the current task in view, with the running commands listed under it. A session that never wrote a task list
shows only its running commands there.

**JOBS** counts the commands the agent is running right now, read from the process tree under the pane (`ps`): each
Bash tool call, foreground or background, and any other child process except MCP servers. The panel under the
plan lists them with their age, the command (unwrapped from Claude Code's shell wrapper) and, after `→`, the
innermost process running under it at the moment. Processes that were detached from the agent (`nohup`, `setsid`,
pods on other hosts) are not attributed to it.

A subagent list alone does not count as work, because finished subagents stay listed with a frozen timer.
Cursor-agent panes use the `esc to interrupt` hint.

## Codex support

Codex state comes from its JSONL transcripts and SQLite databases. WORK follows recorded turn starts and ends on
completion or interruption. ASK requires an unanswered `request_user_input` call; unrecorded permission dialogs
cannot reliably be detected. The idle and sh rules are the same as above. LAST and the preview use pane text, as
for Claude Code.

CONTEXT uses the latest request's tokens and context window. PLAN reads `update_plan` calls. TASK shows the active
plan step, then Codex's own session name, its original title or the directory. IDLE uses the last response or
completed turn; CACHE stays blank. Missing file data leaves the corresponding fields blank.

The quota header shows the remaining percentage for each recorded window, reset time and reading age. These are
file snapshots, not live balance queries. Some third-party providers return no quota. Context usage is not an
account balance. Custom Codex homes are supported; `fleet.sh` uses `fleet --json` for Codex data.

For resumed sessions without their own transcript handle, fleet can run `/status` in the background to recover or
recheck the binding once a minute. It waits until the session is detached and the whole input box is empty,
leaving drafts and attached sessions alone.
Set `FLEET_CODEX_STATUS_PROBE=0` to disable this. Existing shared-daemon sessions may have missing data until bound;
restarting through `fleet codex resume` gives them their own backend and session files.

## Optional settings

Settings live in `~/.config/fleet/config` as `key=value` lines. An environment variable overrides the file.

| Key | Variable | Meaning |
|---|---|---|
| `pinned` | `FLEET_PINNED` | comma-separated session names shown as status lights in the header and marked `◆` in the table |
| `workspace` | `FLEET_WORKSPACE` | directory prefix shortened to `~w` |
| `cache_ttl` | `FLEET_CACHE_TTL` | prompt-cache lifetime in seconds (default 3600, 300 in overage) |
| `rate_file` | `FLEET_RATE_FILE` | quota reading, default `~/.claude/rate-limits.json` |

Two columns need help from your Claude Code status line, and stay blank without it.

The CONTEXT and TASK columns are parsed from a status line shaped like `Model | Ctx:14% | … | task name | …`: the
number after `Ctx:` and the fourth `|` field.

The quota gauge reads a JSON file that your status line script writes:

```json
{"five_hour": {"used_percentage": 27.0, "resets_at": 1795290000}, "written_at": 1795282000}
```

Times are Unix seconds. A reading older than 15 minutes is shown as stale.

## License

MIT
