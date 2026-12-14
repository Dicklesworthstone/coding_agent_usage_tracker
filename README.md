<p align="center">
  <img src="caut_illustration.webp" alt="caut - Coding Agent Usage Tracker" width="800">
</p>

<h1 align="center">caut</h1>

<p align="center">
  <strong>Coding Agent Usage Tracker — monitor LLM provider usage from a single CLI</strong>
</p>

<p align="center">
  <a href="https://opensource.org/licenses/MIT"><img src="https://img.shields.io/badge/License-MIT%2BOpenAI%2FAnthropic%20Rider-blue.svg" alt="License: MIT+Rider"></a>
  <a href="https://www.rust-lang.org"><img src="https://img.shields.io/badge/rust-1.89%2B-orange.svg" alt="Rust 1.89+"></a>
</p>

---

## Quick Install

```bash
# From source (recommended)
cargo install --locked --git https://github.com/Dicklesworthstone/coding_agent_usage_tracker

# Then run
caut usage
```

---

## TL;DR

### The Problem

You're using multiple AI coding assistants—Codex, Claude, Gemini, Cursor, Copilot—each with different rate limits, credits, and usage dashboards. Tracking your remaining quota means:

- Opening 5+ browser tabs
- Remembering different login flows
- Mentally aggregating disparate data formats

### The Solution

**caut** fetches usage data from **16+ LLM providers** through a single CLI command. Human-readable tables for your terminal, or structured JSON/Markdown for AI agents to consume.

```bash
$ caut usage

╭─ Codex (openai-web) ─────────────────────────────────────╮
│ Session  72% left   [========----]  resets in 2h 15m     │
│ Weekly   41% left   [====--------]  resets Fri 9am       │
│ Credits  112.4 left                                      │
│ Account  user@example.com                                │
│ Plan     Pro                                             │
╰──────────────────────────────────────────────────────────╯

╭─ Claude (oauth) ─────────────────────────────────────────╮
│ Chat     85% left   [==========--]  resets in 4h         │
│ Weekly   62% left   [======------]  resets Mon 12am      │
│ Opus     45% left   [====--------]  separate tier        │
│ Account  claude@example.com                              │
╰──────────────────────────────────────────────────────────╯
```

### Why caut?

| Feature | caut | Manual Checking |
|---------|------|-----------------|
| **Single command** | `caut usage --provider all` | Open 5+ dashboards |
| **Rate limit tracking** | Session + weekly + opus tiers | Mental math |
| **Credits monitoring** | Real-time balance | Refresh each page |
| **Status awareness** | Provider outage alerts | Check status pages |
| **Robot mode** | JSON/Markdown for agents | N/A |
| **Cross-platform** | macOS, Linux, Windows | Browser-only |
| **Cost tracking** | Local JSONL scanning | Export CSVs manually |

---

## AGENTS.md

This project includes an [`AGENTS.md`](AGENTS.md) file with detailed guidelines for AI coding agents. If you're an AI assistant working on this codebase, read that file for:

- Toolchain requirements (Rust 2024, nightly)
- Code editing discipline and patterns
- Testing and CI/CD requirements
- Multi-agent coordination via MCP Agent Mail
- Beads workflow integration

---

## Design Philosophy

### 1. Dual-Mode Output

Human mode uses **rich terminal formatting** with colored bars, panels, and progress indicators. Robot mode emits **stable JSON/Markdown schemas** designed for token efficiency when consumed by AI agents.

```bash
# Human mode (default)
caut usage

# Robot mode for AI agents
caut usage --json
caut usage --format md
```

### 2. Provider Abstraction

Each of the 16 providers has a **descriptor** with metadata, branding, and fetch strategies. Adding a new provider means implementing one trait—not touching core logic.

```
┌─────────────────────────────────────────────────────────┐
│                   Provider Registry                      │
│  ┌─────────┐ ┌─────────┐ ┌─────────┐ ┌─────────┐       │
│  │  Codex  │ │ Claude  │ │ Gemini  │ │   ...   │       │
│  └─────────┘ └─────────┘ └─────────┘ └─────────┘       │
└─────────────────────────────────────────────────────────┘
```

### 3. Fail Gracefully

Network timeouts, missing credentials, and provider outages are handled with **clear error messages and partial results**—never crash, always inform.

### 4. Zero Configuration

Works out of the box by detecting installed CLI tools and browser cookies. Optional config file for power users who want to customize behavior.

### 5. CodexBar Parity

A faithful port of [CodexBar](https://github.com/steipete/codexbar)'s CLI functionality to cross-platform Rust, preserving all commands, flags, and output formats.

---

## Comparison

| Feature | caut | CodexBar | Manual |
|---------|------|----------|--------|
| **Platform** | macOS, Linux, Windows | macOS only | Any |
| **Language** | Rust | Swift | N/A |
| **Providers** | 16+ | 16 | 1 per tab |
| **Robot mode** | JSON + Markdown | JSON | None |
| **Installation** | Single binary | App bundle | N/A |
| **Menu bar UI** | No (CLI only) | Yes | No |
| **Memory usage** | ~10MB | ~50MB | Varies |
| **Startup time** | ~10ms | ~500ms | N/A |

---

## Origins

**caut** is a cross-platform Rust port of [CodexBar](https://github.com/steipete/codexbar) by Peter Steinberger. CodexBar is a beautiful macOS menu bar app for tracking AI coding tool usage. caut brings that functionality to the command line, running anywhere Rust compiles.

**Author:** [Jeffrey Emanuel](https://github.com/Dicklesworthstone)

---

## Installation

### From Source (Recommended)

```bash
git clone https://github.com/Dicklesworthstone/coding_agent_usage_tracker
cd coding_agent_usage_tracker
cargo install --locked --path .
```

### From Git

```bash
cargo install --locked --git https://github.com/Dicklesworthstone/coding_agent_usage_tracker
```

### Requirements

| Requirement | Version | Notes |
|-------------|---------|-------|
| **Rust** | 1.89+ | Package minimum; source checkout selects the pinned nightly below |
| **C compiler** | Platform toolchain | Builds the bundled SQLite library |
| **SQLite** | Bundled | No separately installed SQLite library or headers required |

The checkout uses `nightly-2026-08-31` from `rust-toolchain.toml`, including
`rustfmt` and `clippy`. Its Cargo configuration enables nightly compiler options;
run the source-build commands with that toolchain. Keep `--locked` to use the
tested dependency versions.

### Verify Installation

```bash
caut --version
# caut 0.1.0 (abc1234 2026-01-18)
```

---

## Quick Start

### 1. Check Your Usage

```bash
# Primary providers (Codex + Claude)
caut usage

# All configured providers
caut usage --provider all

# Specific provider
caut usage --provider gemini
```

### 2. View Cost Data

```bash
# Claude and Codex local cost scans (the default)
caut cost

# Include Gemini CLI conversations
caut cost --provider all

# Force refresh cached data
caut cost --refresh
```

### 3. Robot Mode for AI Agents

```bash
# Compact JSON (one line)
caut usage --json

# Pretty-printed JSON
caut usage --json --pretty

# Markdown output
caut usage --format md
```

### 4. Include Status

```bash
# Check provider operational status
caut usage --status
```

Gemini reports Google Cloud Service Health incidents for Gemini Code Assist.
Vertex AI reports incidents for Gemini on Agent Platform and online inference.
Both use the same cached feed. The displayed incident is the most severe active
one affecting the selected service, with its latest update time.

---

## Commands

### `caut` (no args)

Prints quickstart help with top commands and examples.

### `caut status`

Check public service health without credentials. Run `caut status` for every
provider, `caut status both` for Codex and Claude, or `caut status claude` for
one service. Use `--json` or `--format md` for structured output. Status is
cached for one minute across invocations. Use `--refresh` to fetch immediately.

`caut status claude --quiet` produces only an exit code. A major or critical
incident returns **2**, a minor incident or maintenance returns **1**, and
operational services return **0**. If any monitored feed is unavailable and
there is no known incident, the result is **3**. Providers without a registered
public feed appear with a null status in JSON and only determine the exit code
when no selected provider has a feed.

### `caut usage`

Show rate limit usage for selected providers.

```
USAGE:
    caut usage [OPTIONS]

OPTIONS:
    --provider <NAME|both|all>  Provider selection (default: both)
    --account <LABEL>           Use specific account
    --account-index <N>         Use account by index (1-based)
    --all-accounts              Query all configured accounts
    --no-credits                Hide credits in human output
    --status                    Fetch provider status
    --offline                   Read saved usage without contacting providers
    --source <auto|web|cli|oauth>  Data source preference
    --web                       Shorthand for --source web
    --timeout <SECONDS>         Per-provider fetch timeout override
    --web-timeout <SECONDS>     Web fetch timeout (default: 30)
    --watch                     Refresh continuously
    --interval <SECONDS>        Refresh interval (default: 30)
    --tui                       Interactive dashboard; implies watch mode
```

Successful usage fetches save an observation scoped to the credential, account,
source and API endpoint. A transient network or service failure can return that
saved observation with a visible age badge and a `cache` object in JSON. The
original error and nonzero exit status remain available to automation. Use
`--offline` to explicitly read saved data without making network requests.
Cached observations retain their original timestamps and do not create new
history samples, renew the shell-prompt cache or drive account recommendations.
Ambient z.ai and Copilot API credentials use the same validated credential and
endpoint as live requests for this scope. Changing either prevents reuse of the
previous login's data, including an observation still in flight. Copilot's
`gh`-only login needs an explicit token for offline caching because the CLI's
active account cannot be established by the passive credential check.

If SQLite history cannot be opened, an observation cannot be saved, or retention
maintenance fails, live usage remains available alongside an account-scoped error.
Both `usage` and `forecast` return a nonzero partial-failure status, and continuous
monitors expose the same degradation without treating a successful provider
request as a network failure. An unsaved observation cannot produce a measured
history forecast; an available reset-based estimate carries `historyError`.
A retention-only error does not discard a successfully saved observation or its
measured forecast. Later successful collection clears the storage diagnostic;
`--offline` continues to read cached observations without opening history.

Continuous watch and the direct terminal dashboard keep separate provider
refresh schedules and publish results as each provider finishes. A slow or
stalled provider does not delay another provider's updates, next refresh or
quota alerts. Each provider has at most one request batch in flight, and its
next scheduled refresh is measured from completion. A provider's `Retry-After`
delay pauses its requests while healthy providers continue polling. Manual
dashboard refreshes share those cooldowns and cannot overlap an active request.
Retained account observations show their original age and degraded provenance;
account, credential and source-selection changes are checked independently of
pending requests and remove the previous selection's displayed data. Obsolete
results cannot update history or trigger account rotation; an eventual rate-limit
response still preserves its provider cooldown. Authentication failures can
recover when the selected credentials change, while provider rate limits remain
in force. Automatic polling records periodic history observations. Closing a
direct monitor cancels its owned provider requests.

Live watch and direct dashboards also retain native Claude, Codex and Gemini
token receipts in the background, independently of quota requests. This keeps
observed costs and sessions available when native logs rotate, even if a quota
request is stalled. Provider selection follows the same configuration as usage
polling. Watch prints receipt-capture failures and recovery transitions on
stderr; direct dashboards show current capture warnings with their errors.
Offline watch and dashboards do not collect receipts or run budget and
notification monitors. Daemon-backed dashboards leave collection and alerts to
their daemon.

Fresh usage observations automatically include time-to-limit forecasts in human,
JSON and Markdown output, including repeated `--watch` refreshes:

```bash
caut usage --provider codex --watch
caut usage --provider claude --json --pretty
caut usage --provider codex --account work --format md
```

The optional JSON `forecasts` object contains `forecastAsOf`, `primaryForecast`,
`scopedForecasts` for individual model quotas, and `providerCostForecast` for a
provider spending cap. Each forecast reports whether the limit is reached,
likely to be reached before reset, or sustainable until reset. Human and Markdown
output explain the evidence as **recent history** or **window pace**. Codex,
Claude, OpenCode Go, Factory and z.ai also expose `secondaryForecast` for their
weekly allowance; Kimi uses that field for its separate five-hour allowance.
Factory, OpenCode Go and z.ai expose `tertiaryForecast` for their monthly allowance.
Each uses that allowance's own observations and reset time. For example, watch
can warn that weekly or monthly quota will run out even when the session limit
is healthy. Model-specific Claude limits use named scoped forecasts so switching
between Opus and Sonnet cannot mix their consumption histories.

Gemini family summaries follow the exact selected model's named history, and
Copilot premium summaries keep request and credit allowances separate. A change
in which model leads a summary cannot manufacture a consumption trend. MiniMax
preserves every named model's history, including models promoted into summary
slots. Older captures without that identity cannot establish a model's trend;
the report waits for usable named observations. Ambiguous summaries use only
available window-pace evidence while named model forecasts remain independent.

Recent-history estimates use only the selected account's observations from the
six hours before the provider observation. `forecastAsOf` is that observation's
timestamp; reading it later does not invent another sample, change its pace or
renew its freshness. Repeated observations at the same timestamp count once.
Stable token IDs or the provider's email and organization keep
accounts separate even when display labels coincide or change. Ambiguous account
labels and history failures remain visible through `historyError`; they never
cause histories from different accounts to be combined.

When a provider supplies no account identity, verified credential scopes keep
its measured history and alert cooldowns separate. These internal scopes are
not exposed in JSON or treated as saved token accounts. Missing or incompatible
quota observations break a history trend instead of joining unrelated windows.

With insufficient history, a primary quota can use window pace when its duration
and reset are known; otherwise it reports `insufficientData`. Scoped and spending
forecasts also include sample counts and reasons when an estimate is unavailable.
Spending uses its counter's own observation timestamp and reported currency or
credit units. Offline observations and failed-refresh fallbacks omit `forecasts`,
so an old estimate is never presented as newly calculated live usage.

With at least four distinct observations in a continuous history segment, a
recent-history forecast also includes `historicalRange`. Its lower and upper
rates are the slowest and fastest measured interval averages, expressed in
percentage points per hour. The accompanying depletion times show what would
happen if either rate persisted. A null time means an idle rate, a reset before
depletion, or no finite representable duration. Duplicate timestamps do not add
evidence; source, identity, allowance, and reset changes break the series.
These are observed-rate scenarios. They are not calibrated confidence intervals,
and future consumption can fall outside the observed range. Automatic rotation
and alerts continue to use their existing point-forecast admission rules.

For a focused report with the same account and source selection, use:

```bash
caut forecast --provider codex --account work
caut forecast --provider claude --all-accounts --json --pretty
caut forecast --provider both --format md
```

The command fetches current usage and reports session, weekly, monthly, named
model, and spending-cap forecasts where supported. JSON uses the same provider
payloads as `usage`, with `command: "forecast"`; this preserves each forecast's
source observation and quota context. Failed requests retain partial output and
return a nonzero status. A saved fallback retains its cache marker and receives
no forecast. `--offline` and continuous monitoring flags are not accepted by
this focused command; use `usage --watch` for ongoing monitoring.

Gemini usage reads the Google sign-in created by `gemini`, including a relocated
`GEMINI_CLI_HOME`, and refreshes expired OAuth credentials when a refresh token is
available. It reports model-specific Code Assist quotas and supports named token
accounts. Gemini API keys do not expose Code Assist subscription quotas.

Claude OAuth also accepts `CLAUDE_CODE_OAUTH_TOKEN` for headless monitoring:

```bash
caut usage --provider claude --source oauth --json
```

Set the token in the process environment before starting caut. A selected saved
account takes precedence; otherwise this override wins over the keyring and
Claude Code's credential files. Account identity stays unknown, and an opaque
token has no locally readable expiration. Doctor reports this source without
borrowing metadata from a local login. Automatic fetching stops if this token
fails; an explicit `--source web` or `--source cli` still selects that source.
Offline results and the shell prompt are isolated by the token. Environment
tokens carry no refresh credential: replace an expired token and restart caut,
or unset the variable to return to the local Claude Code login. See the
[Claude Code environment reference](https://code.claude.com/docs/en/env-vars).

When `CLAUDE_CONFIG_DIR` selects a separate Claude profile, caut reads that
profile's `.credentials.json` and local identity. Claude also isolates macOS
Keychain entries by configuration directory. caut currently supports the default
native Keychain entry only, so it skips that entry for relocated profiles instead
of reporting another account's quota. For a relocated profile stored only in
Keychain, supply an explicit monitoring token or use `--source cli` for Claude's
authentication-status view. See
[Claude Code credential management](https://code.claude.com/docs/en/authentication#credential-management).

For native Claude file logins, a rejected access token can recover when Claude
Code has already persisted a replacement. On HTTP `401`, caut rereads the same
credential file once and retries only when the original account and organization
IDs still match and the replacement token is well formed and not expired. It
verifies a fresh quota measurement within the original timeout before saving
history or offline data. Claude Code continues to own renewal and credential
persistence. Expired logins remain authentication errors, and other OAuth failures
stay visible to monitors. The corresponding failure or rate-limit cooldown
applies, with cached observations retained only for the same credential scope.
Use Claude Code's normal login flow when no replacement is available. Explicit
`--source cli` and `--source web` remain available.

Claude's CLI source reads authentication status without starting a conversation.
caut checks `claude --help` and `claude auth --help` before invoking the supported
`claude auth status` command; older CLIs fall back to local identity metadata.
This source reports identity only. Use OAuth, web, or the local capture below
for Claude quotas; authentication status alone leaves usage unknown.

### Claude Code status line quota capture

Claude Code can pass its observed subscription quotas directly to caut. Merge
this setting into your Claude Code settings (normally `~/.claude/settings.json`),
with `caut` available on the command's PATH:

```json
{
  "statusLine": {
    "type": "command",
    "command": "caut claude-statusline"
  }
}
```

After sending a message in Claude Code, read or watch the capture:

```bash
caut usage --provider claude --source local --json
caut usage --provider claude --source local --watch
caut usage --provider claude --source local --offline --json
```

The status line prints the known five-hour and seven-day percentages, plus a
gateway spend-limit percentage when supplied. It uses Claude Code's documented
[`rate_limits` fields](https://code.claude.com/docs/en/statusline#available-data).
They are available after the first API response for supported subscription or
gateway sessions. Context utilization and estimated session cost are separate
measurements and are not treated as quota.

This source requires explicit `--source local`. The latest reporting session in
the resolved `CLAUDE_CONFIG_DIR` (default `~/.claude`) owns the capture; it is not
attributed to an installed login or a selected saved token account. Use the same
configuration directory when capturing and reading. Only normalized quota data
and hashed profile/session identifiers are saved, without native credentials,
transcript paths, or session metadata.

Local reads discard reset windows and reject captures older than one hour.
Repeated unchanged status line frames do not extend their age. An empty
initialization frame invalidates the previous capture, so offline mode cannot
revive it. Explicit offline reads return the last saved observation with its
original timestamps, while the same reporting session still has current quota.

### `caut dashboard` and `caut usage --tui`

Monitor providers in an interactive terminal, or use the usage command's account
selectors to show saved logins across providers:

```bash
caut dashboard --provider both --interval 30
caut usage --provider claude --all-accounts --tui
```

Panels identify saved account labels and show available quota windows,
model-specific allowances and spending caps. Reset countdowns use the provider's
reported reset timestamp; a window duration alone does not imply a reset time.
Available forecasts include their observation time and evidence. Cached data and
failed refreshes retain the observation age and omit forecasts.

| Key | Action |
|-----|--------|
| Arrow keys or `h` / `j` / `k` / `l` | Move between panels in the current grid |
| Enter or Space | Expand the selected account; press again to return to the grid |
| `s` | Preview the selected saved account as caut's default in a live direct dashboard |
| `y` | Confirm the displayed account-selection preview |
| `n` or Esc in a preview | Cancel without changing the saved default |
| `r` or F5 | Refresh now |
| `?` or F1 | Show help |
| `q` or Ctrl+C | Quit, except while a confirmed account change is being saved |
| Esc outside a preview | Close the result dialog, or quit when no dialog is open |

In a direct live dashboard, select a saved account and press `s` to preview the
change, then `y` to confirm. The change sets the default for future caut
invocations that use the saved selection. For linked Codex and Gemini homes,
the next `caut run` invocation for that provider uses the selected account.
Existing provider sessions retain their login. Explicit `--account` selections
continue to select that account.

The preview stays bound to the same saved account while observations refresh.
Confirmation rechecks its credentials, source configuration, and the previous
default before saving, and records the outcome in `caut switch log` with origin
`tui`. A changed credential or default requires a fresh preview. Cached, offline,
daemon, and unregistered native observations cannot authorize this action.
The dashboard continues updating while it saves the confirmed change. Wait for
the result before starting another selection or quitting. If the terminal is
too small to show the selected account, provider, and previous default,
confirmation stays disabled until those details fit.

The layout adapts to the terminal size and pages through accounts as selection
moves. Refreshes preserve the selected provider and account when it remains
available.

To browse the accounts accumulated by a running daemon, use its saved
observations as the dashboard source:

```bash
caut daemon start --provider both --interval 60
caut dashboard --daemon
caut dashboard --daemon --provider claude --interval 10
caut dashboard --daemon --pid-file ./monitor.json --api-token-file ./caut-api-token
```

Daemon mode defaults to all observed providers. It polls `/accounts` at the
chosen interval, using the same discovery and authentication as `caut query`.
It does not fetch provider credentials or switch installed provider logins.
Press Tab/Shift+Tab to change the provider filter and `o` to cycle account order
within each provider: reported headroom, name, or observation recency. Selection
tracks the stable account ID through sorting, refreshes, and label changes.

Press `H` on an account to open its saved history for the last seven UTC days.
The history view shows daily average and peak primary quota usage, a trend
sparkline, and observed daily cost in USD. Missing observations remain marked
as unknown; they are not treated as zero. The current day is shown through the
read time, and each view identifies the stable account ID it belongs to.
Use the arrow keys to browse other accounts, `r` to reload, `H` to return to
quota details, or Enter to return to the grid. These reads use stored history
without calling the provider. If a history read fails, the previous results
remain visible with their original read time and an explicit warning.

The fleet summary distinguishes available, near-limit, limit-reached, blocked,
stale, and unknown observations. Blocked means the provider explicitly denied
ordinary requests at the observation time. Measured percentages stay visible,
and the account has no usable headroom estimate. MCP exposes the same decision
in `health` and `healthAtObservation`. Near-limit means a reported quota is at least 75%
used; limit-reached means at least one quota is exhausted. These assessments
consider all reported windows, model quotas, and capped spending, without
summing incompatible plans. Legacy/partial records cannot establish available
capacity, and observations over an hour old, future timestamps, elapsed resets,
or invalid counters are marked conservatively. Panels retain their original
observation time and coverage. A failed daemon read leaves the last observations
visible with an explicit connection warning; it never refreshes their age.

### Quota alerts in watch mode, dashboards and the daemon

Quota alerts are opt-in. Add this to `config.toml` to warn at usage thresholds
and when recent history predicts an approaching limit:

```toml
[notifications]
enabled = true
thresholds_percent = [70, 85, 95]
cooldown_seconds = 900

[notifications.channels]
desktop = true  # optional, off by default

[notifications.forecast]
enabled = true
warning_minutes = 60
urgent_minutes = 30
critical_minutes = 10
```

```bash
caut usage --provider both --watch --json
caut dashboard --provider both
# Or select a separate configuration for a background collector:
CAUT_CONFIG=./monitor.toml caut daemon start --provider both
caut daemon logs --lines 20
```

Watch mode and foreground `serve` write `[quota]` warnings to **stderr**; a
background daemon retains them in its log. JSON usage frames on stdout keep
their normal format. Forecast alerts require measured recent history; window
pace estimates do not trigger them. Cached or stale observations do not generate
new alerts.

Direct dashboards (`caut dashboard` and `caut usage --tui`) use the same opt-in
threshold and forecast alerts. A panel shows the three most recent warnings
with UTC observation times, separate from provider errors. Configured desktop
and webhook delivery runs in background workers, and cooldowns survive
restarts. Daemon-backed dashboards rely on their daemon's alerts and do not
send them again when viewing saved observations.

Desktop delivery works in `caut serve`, `caut daemon start`, `caut usage --watch`,
and direct dashboards.
Set `notifications.enabled` and `notifications.channels.desktop` to `true`, then
restart the monitor in your signed-in desktop session. Linux uses `notify-send`
(from `libnotify-bin` on Debian/Ubuntu) and the session notification service.
macOS uses the system `osascript` and Notification Center. The desktop can display
the account and model names from the alert, including on the lock screen if your
system allows notification previews.

Concurrent detections are summarized in one banner showing the most urgent
condition and the number of additional alerts. Banners are at least 15 seconds
apart per monitor. The highest configured percentage or the critical forecast
produces a critical alert. Linux also receives the native urgency level.
Use `caut alerts list` for individual detections or `caut dashboard --daemon`
for the current observations. Native delivery is best effort. If a helper is
unavailable, the monitor continues polling and records the error in its log.

Detections and cooldowns are stored in the usage-history database. Restarting a
monitor preserves each account/source/quota's cooldown, and concurrent watch and
daemon processes with matching notification settings share those decisions.
Recovery below a threshold and a newly observed quota period rearm alerts; these
transitions persist even when no warning is emitted.

Quota detection, including its SQLite initialization and checkpoint transactions,
runs in a separate worker. Its bounded queue receives each accepted provider
result before the display combines refreshes, preserving brief high → low → high
transitions. Slow alert storage applies backpressure to new observations while
the detector's waits remain outside the display and control loops. Exiting
cancels queued observations without waiting for the alert worker's SQLite call;
an outstanding detection checks shutdown before submitting new desktop or
webhook delivery. A failed notification worker remains visible in a direct
dashboard across subsequent usage refreshes.

If the database cannot be opened or updated, the monitor logs a warning,
continues with in-memory cooldowns and retries on later observations. Retry
delays increase from 5 to 60 seconds, so a storage outage does not cause a write
attempt on every refresh. When storage recovers, pending detections are saved
with their original detection times without sending their notifications again.
Recovery merges another monitor's saved state with locally delivered alerts;
corrected reset metadata does not erase a cooldown, while actual quota recovery
and new quota windows still rearm warnings.

The recovery buffer holds at most 4,096 detections and an estimated 4 MiB of
event data. When it fills, the oldest pending detections are dropped with a
warning while live alerts continue. A process exit before recovery can also
leave those unsaved detections absent from history. Settings are read at
startup. Percentages must be
strictly increasing from 1 through 100, cooldowns must be 1–86400 seconds, and
forecast minutes must satisfy `0 < critical < urgent < warning <= 1440`.

#### Quiet hours for desktop and webhook alerts

A daily quiet interval can defer routine notifications while monitors continue
collecting observations and recording detections:

```toml
[notifications]
enabled = true

[notifications.quiet_hours]
enabled = true
start = "22:00"
end = "08:00"
timezone = "America/New_York"  # or "local" for the monitor machine
```

Merge this into your notification settings and restart the monitor. Times use
strict `HH:MM` notation; the start is inclusive and the end is exclusive, and
they must differ. Overnight intervals and daylight-saving changes follow the
selected local wall clock. Quiet hours are disabled by default. Delivery
settings do not reset persisted detection cooldowns.

Terminal warnings and alert history remain available during quiet hours. Desktop
and webhook delivery defer nonurgent quota and budget warnings. The highest
configured quota threshold, utilization of at least 95%, urgent or critical
forecast alerts, and exceeded budgets bypass the interval.

On later monitor refreshes outside quiet hours, pending warnings are delivered
only if fresh observations still confirm the same account, source, allowance or
budget period and warning condition. Recovery, resets, stale or ambiguous
observations, changed accounts and changed budget limits discard the pending
warning. Deferred messages retain their original event ID and detection time;
desktop, generic webhook, Slack and Discord text identifies when they were
first detected.

Pending quota and budget queues each hold at most 256 events, with a 16 KiB
limit per event. They are kept in memory; restarting a monitor retains detection
history and cooldowns but does not replay deferred notifications. Delivery is
best effort: a previously admitted noncritical desktop batch or webhook retry
that reaches quiet hours is discarded rather than held without fresh evidence.
Urgent delivery continues through the schedule.

#### Webhook delivery for headless monitors

Watch mode and the daemon can send quota warnings to a generic HTTP receiver,
Slack incoming webhook, or Discord webhook. Webhooks are opt-in. This minimal
notification configuration enables both threshold and forecast delivery using
the default thresholds and forecast settings described above:

```toml
[notifications]
enabled = true

[[notifications.channels.webhooks]]
url = "https://alerts.example.com/caut"
format = "generic"
events = ["usage.threshold", "usage.forecast"]
```

Merge these settings into your existing notification configuration, then restart
the monitor. Add another `[[notifications.channels.webhooks]]` table for each
destination, up to 16. Replace the URL with your receiver and choose `generic`,
`slack`, or `discord`. Omitting `format` selects generic JSON; omitting `events`
includes `usage.threshold`, `usage.forecast`, `budget.threshold`, and
`budget.unknown`. Desktop delivery can remain enabled alongside webhooks.

Generic payloads contain `schemaVersion`, `eventId`, `event`, `timestamp`,
`severity`, `provider`, `account`, `message`, and the public alert document in
`data`. `timestamp` is the detection time; `data.observedAt` identifies the
underlying observation. Credential tokens and private observation scopes are
not included. Slack receives plain-text blocks. Discord disables mention parsing
and requests confirmation that the message was saved; a configured `thread_id`
query parameter is preserved.

Slow receivers do not block usage polling or other destinations. Each destination
has a queue of up to 64 pending alerts. Transient failures receive up to three
attempts within a 30-second delivery budget, with an eight-second request timeout.
A receiver's `Retry-After` pauses that destination across subsequent alerts, even
when the current alert cannot be retried within its budget. Permanent HTTP errors
and redirects are not retried. HTTPS is required except for HTTP receivers on
loopback addresses.

Requests reuse an `Idempotency-Key` across retries; generic receivers can also
deduplicate using `eventId`. Remote delivery is best effort: a receiver that
ignores the key may show duplicates after an ambiguous timeout. Full queues,
alerts waiting beyond five minutes, and monitor shutdown can discard pending
deliveries. Errors identify the destination by its configuration index without
exposing the webhook URL.

Adding or changing a webhook preserves existing detector cooldowns and does not
replay earlier alerts. Recorded detections remain available through
`caut alerts list`; they are separate from delivery acknowledgements. Check
`caut daemon logs` or the foreground monitor's logs for delivery failures.

### `caut alerts`

Inspect detected warnings without contacting providers:

```bash
caut alerts list
caut alerts list --provider claude --kind threshold --json
caut alerts list --account work --since 2026-11-01 --format md
caut alerts export --export-format csv --output quota-alerts.csv
caut alerts export --provider codex --export-format json
```

List output defaults to the newest 100 events; `--limit` accepts 1–10000. Exports
include all matching events unless a limit is supplied, stream JSON or CSV, and
create a new output file when `--output` is given. Existing files are preserved.
Both commands support provider, exact recorded account label/email, condition
(`threshold` or `forecast`), and `--since`/`--until` filters. Dates use UTC and an
`--until` calendar date includes the entire day; RFC 3339 timestamps are also
accepted.

Records include the observation time, detection time, source, quota, condition,
and detecting monitor (`watch` or `daemon`). They describe what was observed when
the warning was detected; they are not current quota readings or delivery
receipts. Queries are read-only: an absent or older database produces an empty
alert list without creating directories or applying migrations. Normal history
collection applies the additive migration and preserves existing usage data.

#### Durable budget alerts

Watch mode, foreground `serve`, and the background daemon also record budget
transitions when `[notifications] enabled = true`. Configure limits with
`caut budget`, then use the same desktop or webhook destinations as quota alerts.
For a destination that should receive only budget alerts:

```toml
[notifications]
enabled = true

[[notifications.channels.webhooks]]
url = "https://alerts.example.com/caut"
events = ["budget.threshold", "budget.unknown"]
```

`budget.threshold` identifies a warning threshold or an exceeded limit.
`budget.unknown` identifies a transition to incomplete or unavailable evidence.
Cost budgets include the calendar period, reset time, known API-rate cost and
coverage counts. An incomplete scan can establish overspend when its known
subtotal already exceeds the limit; it cannot establish that total spending is
within budget. Provider quota budgets retain their own percentage units and
observation validity. Aggregate cost budgets identify their included providers.

Detection state and events are committed together before sending notifications.
Repeated readings and monitor restarts do not repeat the same condition;
escalations, observed recovery, changed limits and new budget periods can rearm
it. Concurrent monitors using the same budget file share this state. If history
storage fails, external budget delivery is withheld and the monitor reports the
failure while continuing terminal budget output and retrying storage. Desktop
and webhook delivery remains best effort; the saved event records detection,
not remote receipt.

```bash
caut alerts budgets --json
caut alerts budgets --provider claude --since 2026-12-01 --limit 200
caut alerts budgets --account work --format md
```

Budget history is separate from quota-alert exports. Reads support provider,
exact recorded account label, UTC date/RFC 3339 bounds and a limit of 1–1000
(default 100). A provider filter also includes aggregate budgets containing that
provider. Queries do not create or migrate history. Generic webhook payloads
carry a durable `eventId` and the matching `Idempotency-Key`; typed `data.details`
distinguishes cost from quota evidence without exporting scanner paths, raw
scanner errors, credential fingerprints or unknown model names.

### `caut cost`

Scan local Claude Code, Codex, and Gemini CLI session logs for daily token counts
and estimated USD costs, including today and the last 30 days. Alternate log
locations honor `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, and `GEMINI_CLI_HOME`.

```
USAGE:
    caut cost [OPTIONS]

OPTIONS:
    --provider <NAME|both|all>  Provider selection (default: both)
    --refresh                   Ignore cache, rescan files
```

```bash
caut cost --provider both --json
caut cost --provider gemini --json
caut cost --provider all --json
```

Unchanged cost logs reuse a persistent scan cache. Appended, replaced, added or
removed logs, a changed log directory, a new UTC day or a new binary build
invalidate it. `--refresh` forces a fresh scan.

Claude scans identify billable responses by their message ID. Missing, repeated
or enriched request metadata does not charge the same response again; distinct
message IDs remain separate even when they share a request ID. This also
reconciles receipts retained by older versions when the original logs are gone.
Cost, session, report and budget queries use the same reconciled totals. Missing
usage remains incomplete unless a complete observation of that response exists.

Codex scans reconcile modern `token_usage_record` responses with matching legacy
`token_count` summaries, so a response recorded in both formats is charged once.
Response IDs also connect replayed records across active and archived files.
The response's recorded model and billing time determine its model breakdown
and day, even when the summary arrives later. Compaction checkpoints and context
estimates do not create additional billable responses.

Native `.jsonl.zst` rollouts are read directly from both `sessions` and
`archived_sessions`, including additional configured Codex homes. Compressed
receipts participate in cost, session, report and budget queries, retained history
and background collection. Compression and later resumption preserve billing and
session identity. When a plain `.jsonl` and compressed sibling coexist, the plain
journal is authoritative, matching Codex's own reader. A truncated or corrupt
compressed stream leaves coverage incomplete; readable receipts and previously
retained usage remain visible, and incomplete evidence cannot pass a budget check.
Repairing the archive or resuming it as a valid plain journal clears the source
failure on the next scan.

Legacy-only records remain supported. Matching requires recorded response
identity or a summary linked by the native counters; caut does not merge unrelated
responses merely because their token counts are equal. Incomplete log fragments
without that link can therefore retain separate records.

Gemini scans native JSON sessions and append-only JSONL journals under
`~/.gemini/tmp/<project>/chats`, including nested subagent sessions. When
`GEMINI_CLI_HOME` is set, that directory replaces the home directory before
`.gemini` is appended; Gemini's `SANDBOX=sandbox-exec` layout is also supported.
Project attribution uses the recorded `.project_root` marker. Copied responses,
token updates, and conversation checkpoints retain their original response IDs
and are charged once. Rewinding a conversation does not erase consumed tokens.
Cached prompt tokens use the cache-read rate, thinking tokens count as output,
and tool prompt tokens count as input. Long-context rates apply to each
response's full prompt, including cached tokens. The built-in Gemini rates
estimate standard text usage; these logs do not establish audio tariffs, tool
fees, cache storage charges, or subscription bills. Custom prices can override
the estimates below. `both` keeps its Codex-and-Claude meaning; use `gemini` or
`all` to include Gemini costs.

These are API-price estimates from local records. Actual invoices and subscription
charges can differ. `caut cost` includes unknown models in token counts but omits
their dollar cost: a mixed-model total covers only priced responses, and dollars
are unavailable when usage exists but none can be priced. Claude's stats-cache fallback reports tokens
without estimating dollars. `caut session` can use fallback prices for unknown
models and marks those estimates with low confidence.

Built-in OpenAI prices estimate the Standard API tier. A returned API response
that explicitly reports another service tier needs an applicable tier-specific
custom tariff; a generic model-price override cannot price it. Unknown,
conflicting, or `auto` returned tiers remain unpriced. Native Codex token records
do not establish the billed tier; missing tier information retains the Standard
estimate. Nonzero Codex cache-write counts also remain unpriced unless an
applicable custom tariff is configured.

Responses without a usable billing timestamp appear in `undatedUsage` across
native JSON, the daemon, and MCP. This object gives their response count, token
total, unpriced tokens, and estimated dollars for the priced portion. Dated
totals exclude those responses. When no usage can be assigned to a period, its
counts and dollar amounts are unknown. Human and Markdown reports flag this
coverage gap. The CodexBar compatibility format cannot express it and omits
the affected provider with a diagnostic and a nonzero exit status.

Readable responses survive damaged or unreadable transcripts. Native JSON,
daemon, and MCP cost payloads report `sourceIssues` for malformed lines, skipped
links, discovery or read failures, and files that change during scanning.
Amounts then cover only the observed records; a period without readable usage
is unknown, rather than zero. Human reports mark these subtotals with ≥, and
Markdown includes `period_coverage: observed_subtotals_only`. CodexBar output
omits an affected provider and exits with a diagnostic because its format
cannot represent incomplete source coverage. Repairing or replacing a damaged
log invalidates the cost cache automatically.

Claude and Codex usage records must contain valid, nonnegative integer input
and output counts. Missing required counters, invalid numbers and inconsistent
cache counts leave source coverage incomplete; they cannot establish zero
spending. A complete replay of the same response can supply the missing usage.
The shared accounting path applies these checks to cost and session reports,
CLI budget checks, and MCP budget results. Valid responses remain visible as
subtotals, while `caut budget --check` fails until every applicable budget has
complete evidence below its limits and alert thresholds.

Claude's stats-cache fallback also reports incomplete coverage when its
`lastComputedDate` is older than today, invalid, or in the future, or when an
activity day has no per-model token counts. Available token subtotals remain
visible, but a stale cache cannot establish today's usage as zero. Refreshing
the cached scan does not make the underlying Claude cache current.

Each daily JSON entry includes `modelBreakdowns` when the log supplies model
usage. Each row has `modelName`, `totalTokens`, and an estimated `cost` in USD
for its priced responses. A row with unpriced responses also includes
`unpricedTokens`, preserving the known subtotal even when the same model has
both priced and unpriced usage. The 30-day `totals.unpricedTokens` gives the
number of tokens excluded from the dollar amount. The human report shows
today's models and marks partial dollar totals with ≥. Markdown lists daily
model costs for the seven most recent reported dates.

### Custom model pricing

To price a new model or use negotiated rates, add `pricing.toml` to the caut
configuration directory (`CAUT_CONFIG_DIR` overrides the directory). The cost,
session, budget and period-report commands share these rates with the daemon and MCP reports.
`CAUT_PRICING_PATH` can select a separate pricing file:

```bash
CAUT_PRICING_PATH=./team-pricing.toml caut cost --provider claude --json
```

Use ordered pattern rules for rates that cover several model names:

```toml
updated_at = "2026-11-01" # optional date when you verified these rates

[[model]]
pattern = "claude-team-model"
input_per_mtok = 3.0
output_per_mtok = 15.0
cache_read_per_mtok = 0.3
cache_write_per_mtok = 3.75
```

Rates are USD per million tokens. Each pattern is a regular expression matching
the entire canonical model ID after date suffixes and Claude provider prefixes
are removed. The first matching rule sets rates for all prompt sizes. Omitted
cache-read and 5-minute write rates default to the rule's input rate. Claude
1-hour writes use twice the input rate unless `cache_write_1h_per_mtok` is set.

For a complete tariff with optional long-prompt pricing, use an exact model
family entry. Exact entries take precedence over pattern rules and require
explicit input, output, cache-read and ordinary cache-write prices:

```toml
[models."claude-private-model"]
input_per_million = 2.0
output_per_million = 4.0
cache_read_per_million = 0.5
cache_creation_per_million = 3.0
cache_creation_1h_per_million = 7.0 # Optional; defaults to twice input price

# Optional: replace the rates for a response whose total input-side tokens
# exceed this threshold. The threshold includes cache reads and writes.
[models."claude-private-model".long_prompt]
threshold_tokens = 100000
input_per_million = 6.0
output_per_million = 12.0
cache_read_per_million = 1.5
cache_creation_per_million = 9.0
cache_creation_1h_per_million = 21.0
```

These are illustrative rates. Overrides apply to the normalized model family,
including dated snapshots and supported provider-prefixed identifiers. Duplicate
family definitions, missing required rates, misspelled fields, negative or
nonfinite prices, and invalid thresholds are errors. A complete override also
replaces any bundled long-prompt tier; omit `long_prompt` for one tariff at every
prompt size. Models absent from the file retain their bundled prices.

#### Returned API service tiers

If your receipts report a concrete OpenAI service tier, configure its applicable
rates separately. This example uses illustrative negotiated prices:

```toml
[service_tiers.priority.models."gpt-6.2-sol"]
input_per_million = 4.0
output_per_million = 20.0
cache_read_per_million = 0.2
cache_creation_per_million = 5.0

[service_tiers.flex.models."gpt-6.2-sol"]
input_per_million = 1.0
output_per_million = 5.0
cache_read_per_million = 0.05
cache_creation_per_million = 1.25
```

Supported scope names are `priority`, `flex`, `scale`, `fast`, `ultrafast`, and
`batch`. Each entry requires the same complete tariff as an exact model override
and accepts its own optional `cache_creation_1h_per_million` and `long_prompt`
subsection. Model aliases and dated snapshots normalize within each tier;
duplicate aliases in one tier are an error. Tier entries use exact model families
and do not accept pattern rules.

An entry applies only when a returned API response records that concrete tier.
Priority and Flex receipts for the same model can therefore use different rates
while Standard receipts retain their usual prices. Missing tier information and
returned `default` use the ordinary `[models]`, `[[model]]`, or bundled Standard
tariff. A requested tier is not evidence of the tier that served a response.
`auto`, unknown, or conflicting returned tiers cannot be priced by these entries;
those scope names, along with `standard` and `default`, are rejected in the
`service_tiers` configuration. Use ordinary model overrides for Standard prices.

Tier rates apply to retained receipts as well as live logs. Adding only a Priority
tariff leaves Flex usage unpriced; supplying every applicable tariff restores
complete cost and budget totals when source coverage is also complete. If native
logs have disappeared, retained receipts still reprice, but the missing-source
warning and incomplete budget coverage remain. No tier inherits rates or
long-prompt thresholds from another tier or from a generic model override. An
explicit tier tariff also supplies the applicable cache-write prices when the
receipt reports cache writes.

Cost caches include the effective pricing, so adding, changing or removing an
override recalculates costs on the next scan without `--refresh`. An invalid
configuration cannot silently reuse previously cached prices. A missing default
`pricing.toml` uses bundled rates; a missing file explicitly selected with
`CAUT_PRICING_PATH` is an error.

#### Historical tariffs

Preserve the rates that applied when each response was recorded by adding dated
versions for an exact model family. These are illustrative negotiated rates:

```toml
[[historical]]
model = "claude-team-model"
effective_from = "2026-11-01"
[historical.rates]
input_per_million = 2.0
output_per_million = 10.0
cache_read_per_million = 0.2
cache_creation_per_million = 2.5

[[historical]]
model = "claude-team-model"
effective_from = "2026-12-01T00:00:00Z"
[historical.rates]
input_per_million = 3.0
output_per_million = 15.0
cache_read_per_million = 0.3
cache_creation_per_million = 3.75
```

`effective_from` is inclusive. An optional `effective_until` is exclusive; when
omitted, that version ends at the next version's start, or continues indefinitely
if it is the last version. Dates mean midnight UTC. RFC 3339 timestamps require
an explicit offset. Versions are sorted by their effective time, and overlapping
or duplicate versions of a canonical model and tier are rejected.

Omit `service_tier` for Standard or unspecified returned tiers. Set it to
`priority`, `flex`, `scale`, `fast`, `ultrafast` or `batch` on a historical entry
for a separate timeline applying only to that concrete returned API tier.
`historical.rates` requires the same complete tariff as an ordinary exact model
entry, including optional `cache_creation_1h_per_million` and
`historical.rates.long_prompt`. Prompt-size thresholds and response modifiers
apply within the selected version.

A dated timeline is authoritative for its model and tier. A response before the
first version, in an explicit gap, after an explicit final end, or without a
usable timestamp remains unpriced; current rates cannot fill that missing
historical evidence. Cost and period reports preserve known subtotals, budget
checks cannot pass with unpriced usage, and session reports identify their
fallback estimates. Other models and tiers retain their usual pricing.

Selection uses each deduplicated response's event time, including receipts
retained after native logs disappear. Adding a later rate does not reprice older
responses. Changing any effective boundary or tariff invalidates cached costs.
`updated_at` remains the date when rates were reviewed; it does not select a
billing period. Bundled and ordinary custom prices remain current-rate estimates
unless a dated timeline is configured.

### `caut budget`

Check daily, weekly and monthly dollar budgets against deduplicated local Claude
and Codex response logs. Set daily or weekly quota percentage limits for any
provider that reports a matching window. `caut budgets` is an alias; omitting `status` shows the
same report. Human, JSON and Markdown output include limits, known costs,
coverage, alert thresholds and calendar reset times.

```bash
# Create a commented starter file, then edit it to enable your limits
caut budget init

caut budget status --provider both
caut budget --format md

# Print the report and return a nonzero exit status if a check fails
caut budget --check --json

# Choose a different configuration file
caut budget --config ./budgets.toml --provider claude
```

Configuration defaults to `budgets.toml` in caut's platform configuration
directory (`~/.config/caut` on Linux, or `$XDG_CONFIG_HOME/caut` when set).
`--config PATH` takes precedence over `CAUT_BUDGETS`, which takes precedence over
the default path. `init` creates a new file and refuses to overwrite an existing
one. A minimal configuration is:

```toml
[settings]
timezone = "America/New_York"  # IANA time zone, "utc", or "local" (default)
week_starts_on = "monday" # "monday" or "sunday"

[global]
daily_cost_usd = 10.0
weekly_cost_usd = 50.0
monthly_cost_usd = 150.0
alert_at_percent = [50, 75, 90]

[claude]
monthly_cost_usd = 75.0
weekly_usage_percent = 80.0
```

Global limits are **per-provider defaults**: selected providers receive separate
budgets. Provider settings override individual global limits; sections such as
`[claude.override]`, `[codex.override]`, or `[gemini.override]` take priority over
both. Gemini dollar budgets use the same native response records and API-price
estimates as `caut cost --provider gemini`. Alert thresholds
are merged. Periods begin at calendar midnight, the configured start of the week,
or the first day of the month; full months are counted, including 31-day months.
The default calendar uses local time and Monday weeks.

To cap combined spending across providers, configure a separate aggregate budget:

```toml
[aggregate]
providers = ["claude", "codex"]
monthly_cost_usd = 100.0
alert_at_percent = [50, 75, 90]
```

This is one shared limit; `[global]` continues to supply per-provider defaults.
Every configured aggregate member is checked even with `--provider`, so filtering
the report cannot bypass the combined limit. CLI, MCP, daemon budget reports and
watch alerts use the same aggregate result. Missing logs or unpriced responses
retain known subtotals but cannot pass `--check`; known spending can still prove
that a threshold or limit has already been crossed. Unknown model entries in
aggregate results include the provider name.

Cost windows also include a conditional spending forecast once priced responses
span at least one hour within the current period and source coverage is complete.
Human and Markdown reports show the average USD per hour, projected spending and
overage at reset, and a future limit time when the same pace would reach the
limit before reset. The JSON `forecast` object uses `method: "periodAverage"`
and is available in provider and aggregate reports, including MCP and daemon
budget results.

The rate divides known spending by the full elapsed calendar period, including
idle time. Projections use the actual remaining time, so daylight-saving changes
and different month lengths are included. They assume the available receipts
cover the period and future spending continues at that average. Incomplete
sources, unknown prices, undated usage or insufficient observations leave
`forecast` null. Forecasts do not change measured budget health, threshold alerts
or `--check`; an already-reached limit has no future crossing estimate.

Costs are API-rate estimates from local records, so subscription charges and
invoices can differ. Alternate log locations honor `CLAUDE_CONFIG_DIR` and
`CODEX_HOME`. Missing or unreadable logs, malformed or changing files, undated
responses and unpriced models leave coverage incomplete. JSON keeps the priced
lower bound in `knownCostUsd` and makes `spentUsd` null when a complete total is
unavailable. Known spending can still prove that a threshold or limit was
reached. `--check` fails for these warnings, exceeded limits, incomplete coverage,
unsupported limit types, or an absence of configured budgets.

Quota limits use the latest saved observation for each tracked account. Capture
one with `caut usage --provider claude`, for example. `daily_usage_percent`
matches a 1,440-minute provider window, and `weekly_usage_percent` matches a
10,080-minute window. A five-hour session cannot satisfy a daily limit. Calendar
settings apply to dollar budgets. Provider reset times apply to quota windows.

The JSON `quotaBudgets` rows name the account, source, window or model scope,
observed percentage, limit and evidence state. For an 80% weekly limit and a
75% alert, a warning starts at 60% of the provider's weekly allowance. Each
matching meter is checked independently. A missing measurement, a future
timestamp, an observation older than one hour, or a reset already reached
makes the check unknown. Old values remain visible with their observation
times. Legacy rows can still show known windows and crossings. A legacy row
without model-level detail cannot certify that all quotas are below budget.
Deactivated accounts are excluded. A remaining credit balance alone
cannot establish how many credits were spent today.

`caut usage --watch` automatically discovers the default budget file or the path
selected by `CAUT_BUDGETS`, including files created after monitoring starts:

```bash
CAUT_BUDGETS=./budgets.toml caut usage --provider both --watch --json
```

The same budget file enables monitoring in `caut serve`, `caut daemon start`,
and a direct `caut usage --tui` dashboard. Direct dashboards show current budget
health separately from provider errors; offline views and daemon viewers do not
start their own local budget checks.
Read the last completed check with `caut query budget`. The endpoint reports
`disabled` while the selected file is absent and `starting` while a new or changed
valid configuration awaits its first check. A `ready` response includes the full report, its completion
time (`checkedAt`) and the decision from `caut budget --check` (`checkPasses`).
A failed evaluation replaces the preceding result with `failed` and an error.
Reading the endpoint uses the cached result. Budget warnings appear in daemon logs.

Monitors check for budget-file changes every second, reading at most 1 MiB.
Creating or editing a valid file schedules a new check; an invalid file immediately
replaces old health with `failed`, and removing the file returns to silent
`disabled` status. Repairing or recreating it resumes monitoring without a restart.
Only one scan or alert-persistence job runs at a time. If configuration changes
during a job, its result cannot replace current status or enqueue notifications;
the next check waits for that native job to finish. Already submitted external
notifications can still complete. Notification channel settings in `config.toml`
are loaded when the monitor starts.

Alert persistence rechecks the budget generation after acquiring the SQLite
writer lock, so an obsolete check waiting on storage cannot consume a threshold
crossing. Delivery remains best effort after that check: if configuration changes
during the commit-to-delivery boundary, a detection can appear in
`caut alerts budgets` while its notification is withheld. Restoring the same
policy can leave that crossing deduplicated instead of resending it. Durable
history records detections; it does not provide a delivery replay queue.

Budget scans run independently of provider refreshes, with at least one minute
between completed scans and the next scan unless the budget file changes.
Threshold crossings, incomplete
coverage and configuration failures produce transition alerts on **stderr**;
repeated unchanged states stay quiet and provider frames retain their stdout
format. Dollar budgets cover each provider's discovered local responses. Quota
warnings identify the tracked account and meter whose budget changed.

### `caut session`

Inspect costs and token usage from local Claude Code, Codex, and Gemini transcripts, or
aggregate them by project or model. Without other options, `caut session` includes usage
recorded in the preceding 24 hours. `--by-project` (also spelled `--project`)
defaults to the preceding 30 days and ranks working directories by their combined
estimated costs across these providers. Both defaults are rolling time windows ending
at the start of the report.

```bash
caut session --today
caut session --provider codex --list --limit 10 --json
caut session --provider gemini --by-model --json
caut session --id session-id-or-unique-prefix
caut session --by-project --json
caut session --by-project --since 2026-10-01 --until 2026-10-31 --format md
caut session --since 2026-10-01T09:00:00Z --until 2026-10-01T17:00:00Z --json
```

Date filters apply to individual usage records after replayed responses and
resumed transcript fragments are merged and deduplicated. A session resumed
today contributes only its included responses; its older work does not inflate
today's cost. Token counts, models, costs, and session durations reflect the
included records. File modification times do not determine whether usage belongs
in a report.

`--today` starts at local midnight. `--since` and `--until` accept either a local
`YYYY-MM-DD` date or an RFC 3339 timestamp with an explicit offset. The start is
inclusive and a timestamp end is exclusive. A date-only `--until` includes that
entire local day by ending at the following midnight. With only `--since`, the
end is the report's start time; with only `--until`, there is no lower bound.
Invalid or reversed ranges are rejected, and `--today` cannot be combined with
`--since` or `--until`. JSON reports expose the resolved `period.startInclusive`
and `period.endExclusive` bounds.

Without date filters, `--id` searches all local history and reports the available
responses in the matching session; an exact ID takes precedence over a unique partial match.
Missing or ambiguous matches are errors. `--list` likewise searches all history,
showing the newest 10 recorded sessions by default (`--limit` changes the count).
Explicit date filters also work with ID and list queries. Records without a
usable timestamp are excluded from bounded reports with a warning; unrestricted
`--id` and `--list` retain them.

For a single session, `--id` also breaks down spend by model. Each row shows
the number of billable responses, input and output tokens, cache reads and writes,
and estimated cost. JSON exposes these rows under `sessions[].model_breakdown`,
keyed by the model ID recorded in the transcript. Each row's `fallback_cost_usd`
is the portion estimated for models without a configured or built-in price.

Project reports combine matching working directories across providers using the
directory recorded for each response. A resumed session that changes projects
contributes its corresponding responses to each project; date filters do not
borrow a later working directory for earlier usage. A session can count once in
several project rows, while its token counts and costs are partitioned without
duplication. Project durations span the included responses in each group, not
measured active work time.

Missing project evidence and conflicting replay evidence have separate unknown
buckets. A native transcript's storage directory or an older archive's final
session path cannot establish the project of every response. New receipts retain
their project evidence after logs disappear. `projectAttributionComplete` is
false when any included response has missing or conflicting attribution; named
project totals are then observed subtotals even when provider-wide totals are
complete. JSON project rows include `attribution` (`known`, `unknown`, or
`ambiguous`) and `coverageComplete`. Individual sessions expose
`project_attribution`, including `mixed` and `partial` for multi-project sessions.
Reports also flag fallback pricing; `fallbackCostUsd` identifies that estimated
portion independently of project attribution.

Use `caut session --by-model` to compare model usage across the preceding 30 days,
or add `--today`, `--since` and `--until` to select another period. Models are
ranked by estimated cost, with separate rows for each provider and recorded model
ID. Each row reports session and response counts, input and output tokens, cache
reads and writes, total estimated cost, and the portion using fallback pricing.
Mixed-model sessions attribute each response to its actual recorded model.
Archive copies and resumed responses are deduplicated before dates are applied.

JSON exposes the aggregate rows under `models`, with `sessionCount`,
`responseCount`, `inputTokens`, `outputTokens`, `cacheReadTokens`,
`cacheCreationTokens`, `totalCostUsd` and `fallbackCostUsd`. Model cost and token
subtotals reconcile to the report totals. Session counts across model rows can
sum to more than the unique session total because a session may use several
models. `--by-model` cannot be combined with `--id`, `--list`, `--by-project`
or `--by-time`.

Use `--by-time hour` or `--by-time weekday` to see when recorded usage occurs:

```bash
caut session --by-time hour --since 2026-11-01 --until 2026-11-30
caut session --by-time weekday --provider claude --json
caut session --by-time hour --today --format md
```

These reports default to the preceding 30 days and group responses by **UTC**
hour of day or weekday, with Monday first. Hours combine across days and weekdays
combine across weeks. Date filters retain their existing local-date or RFC 3339
semantics. Each row shows distinct sessions, response counts, input and output
tokens, cache reads and writes, and estimated cost. A session spanning several
buckets counts once in each row, so row session counts can exceed the report's
unique session total. Response, token and cost amounts remain partitioned without
duplication. Costs preserve each response's original model, date and service tier.

JSON exposes `activity.groupBy`, `activity.timezone`,
`activity.undatedResponseCount` and `activity.buckets`. Buckets separate
`knownCostUsd` from `fallbackCostUsd`, include their sum as `totalCostUsd`, and
report `pricingComplete` independently of source coverage. Only buckets with
dated observations appear. Undated responses are omitted from both the buckets
and the report's dated totals, counted explicitly and reported as incomplete
coverage. `--by-time` cannot be combined with `--id`, `--list`, `--by-project`
or `--by-model`.

Session, project, model and time reports share the same transcript reader as cost and budget
reports. Readable records survive malformed JSON or invalid UTF-8, and replayed
records remain deduplicated across active files and archives. JSON exposes
`coverageComplete: false` when discovery failures, damaged records or omitted
undated responses may hide usage; `errors` describes the gaps. Human and Markdown
reports label the amounts as observed subtotals. The daemon's `/session`
response exposes the same coverage information. Repairing source files clears
the diagnostics on the next scan.

Cost, session and budget scans retain identified usage receipts in the history
database before applying report dates. Previously observed usage remains available
when Claude, Codex or Gemini rotates or removes its native logs. Replayed responses
and archived copies are reconciled with the same billing identities, and every
report applies the current pricing configuration to the retained token counts.
The archive stores response IDs, model and token metadata, timestamps and project
paths; it does not store prompts, response content, credentials or fixed dollar
amounts. Each provider and set of native source directories has its own archive.

#### Collect receipts from additional Claude, Codex and Gemini profiles

If separate Claude, Codex or Gemini logins already use different directories, include their
local usage in the same cost, session, comparison report and dollar budgets:

```toml
# caut's config.toml
[local_sources]
claude_config_dirs = ["/home/alex/.claude-work", "/mnt/agent-data/claude-personal"]
codex_homes = ["/home/alex/.codex-work", "/mnt/agent-data/codex-personal"]
gemini_config_dirs = ["/mnt/agent-data/work/.gemini"]
```

Each Claude entry names the native configuration directory containing `projects`.
The active `CLAUDE_CONFIG_DIR` remains included; when unset, caut keeps its usual
`~/.config/claude` and `~/.claude` discovery pair. Additional profiles retain
separate archives. Previously retained receipts remain available when the active
profile changes and their source directories are still selected. An older archive
combining the two default directories remains selected only while both directories
are included, because its receipts cannot safely be assigned to just one of them.

Claude's `stats-cache.json` contains summary tokens without response identities.
Those summaries cannot be deduplicated across independent profiles or combined
with receipt totals. A selected profile with only a stats cache therefore makes
combined coverage incomplete: known receipts remain visible, while the omitted
summary is identified in the source diagnostics. With only independent stats
caches, combined token and dollar totals remain unknown. The existing stats-cache
fallback for a single profile or the default discovery pair is preserved.

Each Gemini entry names the runtime directory containing `tmp/<project>/chats`.
The active Gemini CLI runtime is always included. Each selected directory
retains its own archive, so removing a work profile from the list excludes
its receipts from cost, session, report and budget totals. Selecting it again
recovers its observed history even after native journals rotate. Overlapping
message IDs across profiles count once. Each provider accepts up to 32 extra
directories.

The Codex entries are additional homes. The current `CODEX_HOME`, or `~/.codex` when that
variable is unset, remains selected. Configure at most 32 extra homes using
absolute paths for the current operating system; expand `~` and environment
variables before putting a path in the file. Each home contributes its
`sessions` and `archived_sessions` directories. Nearby homes are not discovered
automatically.

Directory aliases do not multiply usage, and copied responses with the same
billing identity count once across selected homes. Each declared home retains
its own archive: adding a home preserves the default home's previously retained
receipts, removing a home excludes its retained usage, and selecting it again
restores available retained receipts. Missing, unreadable or empty selected
homes make combined coverage incomplete. Reports preserve known subtotals;
dollar budgets cannot certify safe headroom from those subtotals.

Live watch, direct dashboards and the daemon read the selected homes on each
collection pass. Source changes invalidate collection and cost caches. These
settings select local token and cost receipts; quota monitoring continues to use
the normal provider account selection. A home directory is source provenance,
not evidence that its receipts belong to a particular account.

Retained usage cannot establish that missing logs contained nothing else. Reports
therefore flag missing sources as incomplete, while budgets can still prove a
limit was exceeded by the known subtotal. Responses without stable billing IDs
remain visible in live reports but cannot be retained safely. Database failures
preserve live subtotals and expose a coverage warning. The archive begins with
the first scan; it cannot recover logs removed before caut observed them.
Running `caut serve`, `caut daemon start`, live `caut usage --watch` or a direct
live dashboard starts automatic local receipt collection for the selected
supported providers, so retention continues between report requests. Collection
does not require configured prices or budgets. A monitor runs one collection
batch at a time, observes provider-selection changes independently of quota
polling, and stops scheduling work when the monitor exits.

On Unix systems with unlimited retention, a monitor can reuse verified collection
counts while both the native files and retained archive remain unchanged. It
rechecks source discovery, file identity and readability, configuration, archive
revision and write access before reusing a result. Appended, replaced or removed
logs, changed Gemini project markers, archive changes or restores, and storage
failures require another full collection. Partial results never establish this
checkpoint. The checkpoint exists only for that monitor process; finite age or
size limits and other platforms continue using full collection so retention
maintenance stays active.

### `caut report`

Compare native token usage and API cost estimates across two adjacent periods,
with totals by provider, session, recorded model ID and project:

```bash
# Last completed UTC week compared with the week before it
caut report

# Last completed UTC calendar month, including Gemini
caut report --period month --provider all --format md

# A custom range compared with the preceding interval of the same duration
caut report --provider codex --since 2026-10-01 --until 2026-10-31 --json
```

`--period week` is the default and covers Monday 00:00 UTC through the following
Monday. `--period month` compares the last completed calendar month with the
preceding calendar month. Months can have different lengths; these comparisons
use period totals, without normalizing them into daily rates. Provider selection
matches `caut cost`: `both` means Claude and Codex, while `all` also includes
Gemini. A single supported provider can be selected explicitly.

Custom `--since` and `--until` accept UTC `YYYY-MM-DD` dates or RFC 3339 timestamps
with explicit offsets. The start is inclusive and a timestamp end is exclusive.
A date-only end includes that whole UTC day; today's date ends at the report's
captured time. Omitting `--until` also ends at that time. Future and reversed
ranges are rejected, `--until` requires `--since`, and custom dates cannot be
combined with `--period`. Both current and previous bounds are included in JSON.

The report scans each selected provider once through the same native receipt
reader and retained history used by cost and session reports. Replays and copied
responses are reconciled before dates are applied. Both periods use the same
pricing configuration, including each response's dated tariff when configured.
Unknown models, uncovered tariff periods or unsupported service tiers keep
their token counts, with `unpricedResponses` and `unpricedTokens`; the report
never substitutes a guessed dollar rate. `knownCostUsd` contains the priced
subtotal and is null when no dollar amount can be established.

Missing, empty or unreadable native sources cannot establish zero usage. Such
periods have null metrics unless readable or retained receipts supply an observed
subtotal. Damaged sources, retained-only receipts and undated records leave
`coverageComplete: false`; undated usage is disclosed separately and excluded
from both periods. Coverage describes the available selected native sources,
not an invoice or a complete account history. Token and count changes require
complete source coverage; dollar changes also require complete pricing. A zero
previous total leaves the percentage change unavailable. A healthy provider's
comparison remains available when a different provider has missing evidence.

Human and Markdown output show the comparison and the reported period's leading
models, sessions and projects. JSON uses the `caut.v1` envelope with `command: "report"`
and includes both periods' breakdowns, coverage and per-provider comparisons.
`--limit` defaults to 20 rows per breakdown and accepts 1–1000; omitted row counts
are explicit and totals always include every observed response. Project rows
use the same response-level directory evidence as `session --by-project`, with
separate unknown and conflicting-evidence buckets. Each period exposes
`projectAttributionComplete` and `omittedProjects`; incomplete project attribution
does not change provider-wide token or cost totals. The report estimates API token costs, without claiming
subscription savings, avoided downtime or productivity gains.

### API providers: z.ai and Copilot

Both providers support saved token accounts and `--all-accounts`. Add credentials
through stdin so they do not appear in your shell history:

```bash
caut token-accounts add --provider zai --label work --activate
caut usage --provider zai --source api --json

caut token-accounts add --provider copilot --label work --activate
caut usage --provider copilot --source api --json
```

z.ai also accepts `ZAI_API_KEY` or `GLM_API_KEY`, followed by the caut keyring
entry. Use a **Coding Plan** key. Its quota response supplies five-hour and weekly
allowances for both token and credit plans, plus the separate monthly MCP
allowance when present. Reset timestamps come from the provider; an absent quota
or reset stays unknown. For a regional endpoint, configure its base URL:

```toml
[providers.zai]
api_base = "https://open.bigmodel.cn"
```

Copilot accepts `COPILOT_GITHUB_TOKEN`, then `GH_TOKEN`, then `GITHUB_TOKEN`,
followed by the caut keyring entry. If none is configured, it can reuse
`gh auth login --hostname github.com`. That CLI fallback is restricted to the
official HTTPS GitHub API; a custom `api_base` requires explicitly configured
credentials. The token needs access to the account's Copilot subscription.

Copilot reports premium requests or AI credits, chat quotas, and completion
quotas when GitHub supplies them. Unlimited or unallocated quotas do not become
invented percentages. GitHub's internal quota endpoint can change independently
of its public API; rejected credentials and malformed quota responses remain
explicit errors.

### Cursor usage and spending

Supply a session cookie from your signed-in `cursor.com` account. Saved accounts
accept either the cookie value or a complete Cookie header through stdin:

```bash
caut token-accounts add --provider cursor --label work --activate
caut usage --provider cursor --source web --json
caut usage --provider cursor --all-accounts --json
```

Cursor also accepts `CURSOR_COOKIE_HEADER` or `CURSOR_COOKIE`, followed by the
caut keyring entry. An explicitly selected account takes precedence. A configured
`providers.cursor.api_base` can point to a compatible proxy or test server.

Usage comes from the dashboard's usage summary. Legacy request quotas and
explicitly confirmed shared weekly allowances are supported, as are monthly
Total, Cursor and Third Party percentages. Fractional percentages retain their
original scale. On-demand spending appears in `providerCost` in USD, with the
reported cap when available; uncapped spending remains visible without an
invented utilization percentage. Separate finite team pools remain visible as
scoped allowances.

Optional identity and supplemental quota requests share a bounded time budget.
Slow or unavailable supplemental endpoints therefore do not discard a valid
usage summary. The dashboard endpoints are internal and can change independently
of Cursor's public API.

### Antigravity CLI quota observations

Antigravity CLI delivers its model-group quotas to the configured status line
command. To let caut receive those observations, add the following block to
`~/.gemini/antigravity-cli/settings.json` and start the CLI. The command must be
on the CLI's PATH. If you already use a custom status line, pass the same JSON
input to both commands in your existing script.

```json
{
  "statusLine": {
    "type": "command",
    "command": "caut antigravity-statusline",
    "stack_with_default": true
  }
}
```

Open `/usage` inside Antigravity to refresh its quota view. Run
`caut usage --provider antigravity --source local --json` to read the most
recently delivered observation. The hook runs silently and stores the reported
identity, observation time and quota windows in caut's cache. Workspace paths,
conversation titles, and transcripts are excluded. The hook and reader must
use the same cache directory. With several CLI sessions sharing that directory,
the last published frame supplies the account.

Each enabled bucket with a remaining fraction becomes a named scoped window.
Absolute or relative resets are anchored to the capture time. Elapsed windows
are omitted and captures an hour old or from the future are rejected. Buckets
reporting only an amount lack the capacity required to calculate a percentage.
`updatedAt` is the time caut received the frame. [Antigravity status line documentation](https://antigravity.google/docs/cli/statusline/)

### Kimi Code subscription quotas

Kimi supports saved token accounts, `--all-accounts`, `KIMI_CODE_API_KEY`,
`KIMI_API_KEY`, and the caut keyring entry, in that order. Use a **Kimi Code**
credential, rather than a Moonshot Platform pay-as-you-go key:

```bash
caut token-accounts add --provider kimi --label work --activate
caut usage --provider kimi --source api --json
```

The current [official Kimi Code quota contract](https://github.com/MoonshotAI/kimi-code/blob/main/packages/oauth/src/managed-usage.ts)
supplies independent seven-day and five-hour ratios, plus monthly total and
monthly coding allowances when included in the subscription. All reported
windows retain their own reset times; missing limits stay unknown. Monthly
allowances appear in `usage.scoped` without an invented thirty-day duration.
Explicit monthly extra-usage spending and a positive enabled spending cap appear
in `providerCost` in the currency reported by Kimi. A disabled cap is represented
as uncapped spending. No account identity is inferred from another local login.

The default endpoint is `https://api.kimi.com/coding/v1/usages`. For the global
region, set `KIMI_CODE_BASE_URL=https://api.kimi.ai/coding/v1` or configure
`providers.kimi.api_base` with that base URL. The config setting takes precedence.
Offline observations are scoped to the exact credential and effective endpoint.

### MiniMax M Plan and Coding Plan quotas

MiniMax supports saved subscription token accounts and `--all-accounts`. Add a
key through stdin, then query the active account:

```bash
caut token-accounts add --provider minimax --label work --activate
caut usage --provider minimax --source api --json
```

An explicitly selected or active token account takes precedence. Otherwise,
credentials resolve from `MINIMAX_CODING_API_KEY`, then `MINIMAX_API_KEY`, then
the caut keyring. Use a subscription key for the configured region.

Reports preserve independent five-hour and weekly allowances, including current
percentage-based responses and legacy remaining-count responses. Additional
model and service limits appear as scoped windows, and explicit unlimited
allowances are labeled. Missing or malformed quota data produces an error.
This command reports quotas without estimating MiniMax dollar spending.

The default endpoint is `https://api.minimax.io/v1/token_plan/remains`, following
the [MiniMax subscription quota API](https://platform.minimax.io/docs/m-plan/faq).
For mainland China:

```toml
[providers.minimax]
api_base = "https://api.minimaxi.com"
```

Custom base prefixes are preserved; caut appends `/v1/token_plan/remains`.
Only HTTP 404 or 405 triggers a retry at
`/v1/api/openplatform/coding_plan/remains` on the same configured host.
Authentication errors do not switch accounts or regions. Reset times use valid
future absolute timestamps supplied by the API; missing timestamps or relative
timers alone leave the reset unknown.

### Factory / Droid

Factory uses the authenticated [billing limits API](https://docs.factory.com/api-reference/organization)
to report independent Standard 5-hour, 7-day and 30-day quotas, plus the
corresponding Droid Core quotas. Limits require an active paid subscription.
Standard windows appear in the primary, secondary and tertiary slots; Core
windows appear in `usage.scoped`.

```bash
caut token-accounts add --provider factory --label work --activate
caut usage --provider factory --source api --json
```

Credential precedence is the selected token account, `FACTORY_API_KEY`,
`FACTORY_BEARER_TOKEN`, the caut keyring, then `FACTORY_API_KEY` in
`~/.factory/.env`. The request uses the credential's default Factory scope.
API keys are scoped to their own organization.

A visible prepaid extra-usage balance appears as `credits.remaining` in USD.
A missing or member-hidden balance remains unknown. Unlimited windows are
omitted from metered-quota output. When every window is unlimited, no percentage
windows are returned, and the human view may describe rate limits as unavailable.

### Vertex AI project quotas

Vertex AI reads measured project quotas from Google Cloud Monitoring. Enable the
Monitoring API and use an identity with `monitoring.timeSeries.list` access to
the selected project.

```bash
# Use the authorized-user ADC created by gcloud
gcloud auth application-default login
GOOGLE_CLOUD_PROJECT=my-project caut usage --provider vertexai --source oauth

# Use an existing service-account, impersonation, or workload-federation ADC file
# Requires gcloud on PATH; the native CLI obtains a token for each quota refresh
GOOGLE_APPLICATION_CREDENTIALS=/path/to/workload-adc.json \
GOOGLE_CLOUD_PROJECT=my-project \
caut usage --provider vertexai --source oauth --json

# Or supply an OAuth access token explicitly
GOOGLE_CLOUD_PROJECT=my-project \
VERTEXAI_ACCESS_TOKEN='OAUTH_ACCESS_TOKEN' \
caut usage --provider vertexai --source oauth --json
```

`GOOGLE_CLOUD_ACCESS_TOKEN` is also supported. ADC lookup honors
`GOOGLE_APPLICATION_CREDENTIALS` and `CLOUDSDK_CONFIG`; authorized-user ADC can
refresh tokens using its own client and refresh credentials. Selected token
accounts accept an access token or authorized-user credential JSON. Include
`project_id` in saved credential JSON to bind it to a project. Selected
credentials never fall back to another local account.

File-backed `service_account`, `impersonated_service_account`, and
`external_account` ADC use the installed `gcloud auth application-default
print-access-token` command. Each refresh pins the selected file and project,
uses an isolated Cloud SDK configuration, and removes inherited Cloud SDK auth
overrides. The existing ADC file is not rewritten. Changes to its contents or
resolved path during collection invalidate the observation.

Federation supports file, URL, and AWS credential sources. Executable-sourced
federation is rejected. A federated identity without a fixed impersonated service
account can be queried, but its quota result is not cached for offline reuse.
The CLI token exchange has bounded output and a timeout; its raw diagnostics
and token are not included in caut errors. A failed exchange never falls back
to gcloud's active account.

Saved token accounts still accept an access token or authorized-user JSON;
workload credentials must be selected through an ADC file. Raw access tokens
must be replaced when they expire. Metadata-server-only authentication remains
unsupported; supply an OAuth access token for that identity instead.

Observations use the account label `project:<project-id>`. History and cache remain
isolated by project even when the same saved credential accesses multiple projects.
Allocation and rate-v2 gauges appear in `usage.scoped`, labeled by quota, limit,
location and additional dimensions. Rate resets require explicit window metadata.

[Google's allocation metrics](https://cloud.google.com/monitoring/api/metrics_gcp_p_z#serviceruntime)
may repeat unchanged values only daily. Allocation usage and limits therefore
allow a 25-hour lookback; rate-v2 usage requires a measurement within 15 minutes.
`updatedAt` retains the actual observation time. Missing, stale, unlimited or
ambiguous quotas stay unavailable. Dynamic Shared Quota has no fixed utilization
percentage, and these gauges do not produce spending or depletion forecasts.

### `caut accounts`

Inspect and manage accounts recorded by successful usage fetches and the monitor:

```bash
caut accounts list --provider claude
caut accounts list --all --json
caut accounts show ACCOUNT_ID --limit 20 --format md
caut accounts label ACCOUNT_ID work
caut accounts label ACCOUNT_ID --clear
caut accounts deactivate ACCOUNT_ID
caut accounts reactivate ACCOUNT_ID
```

Listings include the latest saved quotas, credits, spending, source and freshness;
`show` also includes bounded observation history. Select an account by registry
ID, exact email or exact label. Ambiguous names require an ID or provider filter.
Custom labels survive later observations, and clearing a label restores the most
recent provider label. Deactivation hides an account from the default listing
while retaining its history; a new successful observation makes it active again.
Viewing, labeling and reactivating accounts never make old usage appear freshly
observed. Use `token-accounts` to configure authentication credentials.

#### Fleet utilization and rotation analytics

Compare observed account usage and inspect which accounts received successful,
failed or still-pending switches:

```bash
caut accounts analytics --provider claude --days 30 --json
caut accounts analytics --account ACCOUNT_ID --since 2026-12-01 --until 2026-12-03 --format md
caut accounts analytics --provider gemini --scope gemini-3.1-pro --max-gap-minutes 30
```

The report keeps each account, source, quota kind and window duration separate.
It shows sampled mean and maximum utilization, observed percentage-point
consumption, comparable interval coverage, and incoming/outgoing switch outcomes.
Native-login switches and changes to caut's saved-token default have separate
totals. Reset crossings, falling counters, missing measurements and long gaps do
not establish consumption. These measurements do not estimate tokens, dollars or
hours active.

Accounts with little or old evidence are identified explicitly. Recommendations
require a fresh, complete saved observation and enough headroom in every measured
constraint (`--min-remaining`, default 20%). They are grouped by comparable quota
identity and require live validation before switching. Latest-observation
freshness and recommendations use the current clock even when the requested
historical interval ends earlier. The command makes no provider requests or
credential changes.

`--dormant-days` defaults to 7 and describes time since the last observation;
missing observations do not prove inactivity. UTC dates are supported, and
`--until YYYY-MM-DD` includes that whole date, bounded by the current time. Reads
are limited to 200 accounts, 10,000 observations per account, 100,000 observations
in total and 9,999 switch events per namespace; truncation is reported explicitly.
Missing history produces an empty report without creating a database.

### `caut history patterns`

Inspect when an account tends to have the highest observed quota utilization.

```bash
caut history patterns --provider claude --account work --days 30 --by hour
caut history patterns --provider codex --window secondary --by weekday --json
caut history patterns --provider claude --scope Fable --by weekday --json
```

`--by` accepts `hour`, `weekday`, `week-of-month` (days 1–7 through 29–31), and
`month` (January through December). All buckets use UTC. `--window` selects
`primary` (default), `secondary`, or `tertiary`. Use `--scope` for an exact
model-quota label. Scopes with the same label and different quota kinds have
separate series. Older observations lacking full model detail contribute no
scoped samples. Select an account by its registry ID, exact label, or exact
observed email. Omitting the selector shows each identified account separately,
including deactivated accounts.

The report gives the number of observations, arithmetic mean and maximum
percentage used within each bucket. Sources and window lengths remain separate.
Repeated reads of the same stored observation count once. Buckets without a
usable measurement are omitted. Results cover the retained detailed history for
the requested number of days. Frequent polling contributes more samples. For
example, a 75% hourly average means the selected quota was three-quarters used
on average when sampled during that UTC hour.

### `caut history anomalies`

Find unusually fast quota consumption in retained account history:

```bash
caut history anomalies --provider claude --account work --days 30 --json
caut history anomalies --provider codex --window secondary --min-increase 10
caut history anomalies --provider gemini --scope gemini-3.1-pro --format md
```

Each account, source and quota keeps its own rolling baseline. By default, a
spike must exceed the preceding 20 intervals' mean by both three standard
deviations and five percentage points per hour, with at least eight prior
intervals available. Use `--baseline-intervals`, `--min-samples`, `--sigma` and
`--min-increase` to tune those requirements. `--max-gap-minutes` defaults to 60.

Reset crossings, falling counters, duplicate timestamps, missing quotas and long
gaps do not establish consumption intervals. Gemini, Copilot and MiniMax summary
slots can change quota identity, so select an exact saved `--scope` label for
those providers. Vertex allocation gauges are excluded. The report identifies
insufficient evidence and truncated history explicitly; zero detected spikes
does not establish that missing or compacted history was normal. Analysis reads
at most 20,000 recent observations per account and displays the newest 100
anomalies by default (`--limit` changes the display limit). It makes no provider
requests and does not change stored history.

### `caut history export`

Export detailed observations for analysis. The default interval is the last 365 days.

```bash
caut history export --provider claude --format json --output usage.json
caut history export --format csv --limit 1000 --output usage.csv
```

Use the same provider and account selector to chart one account and export its
observations.

```bash
caut history show --provider claude --account Work --days 30
caut history export --provider claude --account Work --format csv --output work.csv
```

Use an exact registry ID, email or label. If several accounts match, use
the registry ID shown by `caut accounts list`. The chart includes daily
summaries retained after compaction. Exports contain the detailed observations
still available for the selected account, with the row limit applied after
account selection.

Use `--since` and `--until` with a date or RFC3339 timestamp to select a period.
Exports keep the existing summary fields and include the full stored observation:
JSON adds `usage` and `usage_complete`; CSV appends `usage_complete` and a quoted
`usage_json` column. Model-specific quotas, spending limits, reset descriptions
and identity metadata survive either format. Older records are explicitly marked
incomplete because those fields were not retained when they were captured.

Exports read one consistent SQLite snapshot, so concurrent collection and
retention cannot change the records between pages. Full observations are decoded
in bounded pages and written through temporary disk storage; memory does not
grow with the total number of exported observations. Newest observations come
first, with snapshot IDs breaking timestamp ties. Time-zone offsets and
subsecond timestamps retain their exact chronological order.

The command first scans the selected providers' timestamp metadata to build a
temporary ordering index. `--limit` bounds the full observations read and
exported; it still requires that metadata scan and valid indexed timestamps.
Full observation documents excluded by the provider, date or row limit are not
decoded and cannot block the export. If a selected document is corrupt, the
command preserves any existing output file and emits no partial export to
stdout. A completed file export replaces its destination atomically.

### `caut history backup`

Create a standalone SQLite copy of the complete history database while caut is
running. The copy includes all retained observations, account identities, daily
summaries, alert history and schema metadata. Use a fresh destination filename.

```bash
caut history backup --output usage-history-backup.sqlite
```

SQLite includes committed observations from the live write-ahead log. The command
performs a full SQLite integrity check on the copy before publishing it,
including agreement between index entries and table rows. A failed check leaves
the requested destination unpublished. Verification scans the complete copy and
can take longer for large histories. JSON and CSV exports contain detailed
observations only.

### `caut history repair`

Recover missing or inconsistent indexes into a new standalone SQLite database:

```bash
caut history repair --output usage-history-recovered.sqlite
caut history repair --output usage-history-recovered.sqlite --json --pretty
```

The command takes a consistent snapshot, including committed WAL observations,
and rebuilds indexes from caut's trusted migration definitions for the database's
recorded schema version. It preserves the application tables, observations,
account records and migration ledger, then checks SQLite integrity, foreign keys
and account ownership before publishing the copy. Older supported schema versions
stay at their recorded version.

Recovery leaves the active database in place and requires a fresh output path.
Existing destinations and journal files are never replaced. Unsupported or
altered schemas, unrecognized objects, damaged table data, and orphaned or
cross-provider account links cause failure without publishing a repaired file.
This command repairs indexes; it does not reconstruct lost table records or
automatically activate the recovered copy. Keep the original database and review
the recovered file before adopting it through an offline restore procedure.

### `caut auth refresh`

Refresh the Codex CLI's existing managed ChatGPT login:

```bash
caut auth refresh codex
caut auth refresh codex --json
CODEX_HOME=/path/to/profile caut auth refresh codex

# Renew a saved native home without changing the selected account or ambient login
caut auth refresh codex --account work --json
caut auth refresh codex --account-index 2
```

The installed Codex CLI owns token renewal and credential persistence. The
command checks the native authentication mode and account identity, requests a
refresh, and confirms that the access token changed. It has a 30-second deadline
and never starts a login flow or conversation. Tokens and raw CLI diagnostics
are excluded from output. If the CLI returns an unchanged token, caut reports
an unconfirmed refresh instead of claiming success.

Use `--account <label>` or `--account-index <1-based index>` for a Codex account
registered with `--native-home`. The label is matched case-insensitively. The
selected home must still contain its enrolled user and workspace in Codex's file
credential store. Renewal is bound to that home, and success requires the new
access token to be persisted there. The JSON response includes `selectedAccount`
when a saved account was selected. Other native homes and the saved default are
unchanged. Without either selector, the command continues to honor `CODEX_HOME`.

This command supports Codex only. API keys, externally managed tokens, and saved
static tokens require renewal through their credential owner. A missing,
ambiguous, or replaced linked account stops the command. For a revoked or expired
login that cannot be refreshed, use `codex login` with that home's `CODEX_HOME`.

Ordinary Codex usage collection, including `--source oauth` and linked native
accounts, also attempts one managed native renewal when its access token is
expiring or the usage API returns HTTP `401`. Recovery verifies the original user,
workspace, credential file, and
persisted replacement before retrying. It takes a fresh quota measurement under
the new credential scope within the existing provider timeout; an account change
during that measurement still prevents caching or recording the result.
Automatic recovery requires the native file credential store; an explicit
keyring, auto, or ephemeral store and environment-supplied Codex credentials are
left to their credential owner. Concurrent requests within the same monitor
share the renewal operation. Permission failures (`403`), rate limits (`429`),
and network/server failures do not trigger token renewal.

### `caut run`

Run Codex or Gemini using a saved, linked native home. The selected login applies
to this invocation, including an interactive terminal session or a noninteractive
task:

```bash
caut token-accounts add --provider codex --label work --native-home ~/.codex-work
caut run --provider codex --account work --dry-run --json
caut run --provider codex --account work
caut run --provider codex --account work -- exec "Review the failing tests"

# Choose a linked profile for this invocation from its live quota
caut run --provider codex --min-remaining 20 --dry-run --json
caut run --provider codex --min-remaining 20 -- exec "Continue the implementation"

# Use an existing Gemini CLI home containing .gemini/oauth_creds.json
caut token-accounts add --provider gemini --label work --native-home ~/.gemini-work
caut run --provider gemini --account work --dry-run --json
caut run --provider gemini --account work -- --prompt "Review the failing tests"
caut run --provider gemini --min-remaining 20 -- --prompt "Continue the implementation"
```

Use `--account <label>`, `--account-index <1-based index>`, or omit both to use
the provider's saved active account. The account must have been registered with
`--native-home` and must still contain the enrolled login. A missing
selection, copied static token, unavailable home, changed login, or unsupported
credential store stops the launch. Token renewal for the same identity is allowed.

Use `--min-remaining <percent>` to choose from linked homes using current quota.
The active linked account stays selected when every measured limit has enough
headroom; otherwise caut selects the linked account with the most capacity in
its tightest limit. Static-token accounts are excluded before fetching. This
mode cannot be combined with `--account` or `--account-index`, and even a zero
threshold requires positive usable headroom.

Every linked home must be observed successfully. A fetch or storage error,
cached fallback, changed saved account, changed source policy, or no qualifying
current quota stops the launch. The saved registry, credential scope, quota
freshness and native profile are rechecked before execution. The selection
applies to the new process and preserves the saved default.

If a linked Codex login needs native renewal during selection, caut confirms the
replacement and measures its quota again before launching. A successful renewal
can therefore complete the launch in the same invocation.

A quota-aware `--dry-run` performs normal live quota reads and history/cache
recording, then reports the chosen account, measured headroom, threshold,
observation time and selection reason. It does not start a native process. An ordinary
`--dry-run` without the threshold remains a local profile check.

For Codex, the child receives the verified `CODEX_HOME`, the file credential store,
ChatGPT login mode, the enrolled workspace, and the OpenAI model provider.
Ambient API/access-token overrides are removed. Execution uses Codex's
`--no-daemon` option to keep the invocation attached to the selected home; the
installed Codex must support that option. Arguments after `--` are passed directly
to Codex, without a shell. Authentication commands, configuration/profile
overrides, alternate providers, and remote/server routing are rejected because
they could change the launch destination.

Use separate short flags and values, such as `-m <model>`. To pass a literal
prompt that resembles a reserved command or option, include Codex's own `--`,
for example `caut run --provider codex -- exec -- "login"`.

For Gemini, the home must already contain `.gemini/settings.json` with
`security.auth.selectedType` set to `oauth-personal`. Sign in with Gemini CLI
using that `GEMINI_CLI_HOME` before registering the link. Launching pins that home,
the enrolled project when present, and the normal Code Assist endpoint. Conflicting
API keys, access tokens, ADC and project overrides are blanked in the child so a
native `.env` file cannot restore them. Gemini retains ownership of token refresh
and its native credential file.

System, user and workspace settings must permit that OAuth login. External auth,
sandbox, worktree and remote-control routing are not supported for a linked
Gemini launch. Conflicting settings or sandbox environment files stop execution;
caut does not rewrite them. Native settings and environment files are checked
again alongside the login before handing over the terminal. Gemini accepts
ordinary coding flags after `--`, such as `--prompt`, `--model`, `--resume` and
`--output-format`; a second `--` marks literal positional prompts.

Standard input, output, and error belong to the native CLI during execution. On Unix,
the CLI replaces caut, retaining terminal control, signals, and the native exit
status. `--dry-run` verifies the selection and reports the account, native home,
executable, and process scope; it omits prompts, arguments, and credentials.
Output format flags describe the preview or caut errors; put native output flags,
such as Codex's `exec --json` or Gemini's `--output-format json`, after `--`.
Launching does not change caut's saved default
or rewrite a provider login. Already-running coding sessions keep their accounts.

### `caut token-accounts`

Save named credentials for providers that support token accounts.

```bash
# Reads the credential from stdin when --token is omitted
caut token-accounts add --provider zai --label team --activate
caut token-accounts list --provider zai
caut token-accounts use --provider zai --label team

# Follow the login in another Codex home, including tokens renewed by Codex
caut token-accounts add --provider codex --label work --native-home ~/.codex-work
caut usage --provider codex --account work --json

# Link a separate Claude configuration directory and verify its quota identity
caut token-accounts add --provider claude --label work --native-home ~/.claude-work
caut usage --provider claude --all-accounts --json

# Link Gemini's file-backed login; this home contains .gemini/oauth_creds.json
caut token-accounts add --provider gemini --label work --native-home ~/gemini-work
caut usage --provider gemini --all-accounts --json

# Bind an enterprise Code Assist project when it is not in the credential file
caut token-accounts add --provider gemini --label enterprise \
  --native-home ~/gemini-enterprise --native-project my-cloud-project

# Select one account or query saved accounts across providers
caut usage --provider zai --account team
caut usage --provider zai --all-accounts --json
caut usage --provider both --all-accounts --json
caut usage --provider all --all-accounts --offline --json
```

Ordinary usage and MCP queries use the provider's saved active account by default,
falling back to local credential discovery when none is configured.
`--all-accounts` expands each selected provider independently, including
configured provider lists. Providers without saved accounts or token-account
support use local credentials. Successful accounts remain in the output alongside
errors from failed accounts. `--account` and `--account-index` require a single
provider. `--source cli` and `--source local` use the provider's own local source
unless an account is explicitly selected. Claude's local source reads the
reporting session's quota capture and rejects saved-account selectors.
Activating an account changes caut's default; the provider's own CLI login
remains independent.

A linked Codex home must use Codex's file credential store. Registration records
its directory and a fingerprint of the signed-in user and workspace. Each poll
reads the current login from that home. With native recovery enabled, an expired
token or an OAuth 401 triggers one renewal through Codex and a fresh quota
measurement. `caut auth refresh codex --account <label>` explicitly renews a
selected linked home. Renewal requires a refreshable file-backed login and
confirmation that Codex persisted the new token for the enrolled user and
workspace. A revoked login still requires signing in with Codex. If you sign in
as a different user or workspace in
that directory, remove the old link and register the new login. Registering a
home or a verified login a second time reports its existing label. This keeps a
new link from duplicating that quota in `--all-accounts`. Linked homes work with saved-account
selection, watch and rotation.
The account registry contains no copy of the linked tokens, and conversion to
CodexBar reports an error for registries containing linked homes.

A linked Claude home is the value of `CLAUDE_CONFIG_DIR`. A separate home must
contain `.credentials.json` with a Claude OAuth access token and `.claude.json`
with its account and organization UUIDs. For the default `~/.claude` directory,
the neighboring `~/.claude.json` account file is also supported. Registration
pins the canonical directory and file paths, plus a one-way account/organization
fingerprint. It stores no access token, refresh token, email or account UUID.

Every live quota fetch first verifies the token's account and organization with
Claude's OAuth profile endpoint. A replaced token cannot inherit an old login's
label or history just because `.claude.json` still names that login. Native
token renewal for the same account is followed by reading the files again;
credentials and metadata are rechecked before publication. Missing files,
redirected paths, expired access tokens, changed logins and identity-probe errors
remain visible as failed account observations. Other environment tokens and
default Keychain entries cannot supply a missing linked login. Offline results
require an observation cached for the exact current linked credential generation.

Claude links support usage, forecasts, watch, dashboards, daemon monitoring,
MCP and saved-account rotation. They require file-backed subscription logins;
keychain-only and Claude Console profiles are not linked. Token renewal remains
owned by Claude Code. Native launch currently supports Codex and Gemini. Selecting a
quota profile does not automatically add its local transcripts to cost reports;
receipt source directories are configured separately.

A linked Gemini home is the value of `GEMINI_CLI_HOME`, containing
`.gemini/oauth_creds.json`. It requires file-backed user OAuth credentials with a
refresh token. Each collection reads that file again, so native access-token
renewal is followed without copying tokens into caut's registry. Registration
pins the canonical home and credential path, together with a one-way login
fingerprint. A missing or redirected file, replaced login, or credentials that
change during collection prevents the observation from being published or reused
from cache. Other ambient tokens, application-default credentials and native
account-cache files cannot supply a missing linked login.

Use `--native-project` to bind the link to a specific Code Assist project.
Otherwise caut retains a project recorded in the credential file at enrollment,
or lets Code Assist discover the project. Process-wide project variables and
native `.env` files do not override a linked account's project. Duplicate links
to the same home or the same identifiable login are rejected, even with different
requested projects: Code Assist can resolve those projects to the same managed
quota. Distinct Google logins can each have their own linked project.

Gemini links read the plaintext credential file only. Encrypted or keychain-only
stores are not read, and `GEMINI_FORCE_ENCRYPTED_FILE_STORAGE=true` rejects a
plaintext link. When an ID token supplies the Google account subject, native
renewal may replace the refresh token for that same subject. Without that
identity evidence, a changed refresh token requires registering the link again.
Links work with usage, forecasts, watch, daemon monitoring, MCP and saved-account
rotation. `caut run --provider gemini` also launches the linked login for a new
local process, including optional live-quota selection with `--min-remaining`.

Preview a quota-based rotation or apply it to caut's saved default:

```bash
caut token-accounts rotate --provider codex --min-remaining 20 --json
caut token-accounts rotate --provider codex --min-remaining 20 --apply
```

Rotation fetches the configured accounts and keeps the active one when all its
measured limits have sufficient headroom. Otherwise it selects the account
with the most capacity in its tightest limit. Model-specific quotas and capped
spending are included. A cached observation or a wallet balance alone cannot
establish a current percentage. If no account qualifies, the command returns
a nonzero exit status. Applying a switch rechecks the saved credentials under
the account-file lock to avoid overwriting a concurrent change. A preview or MCP
recommendation preserves the shell prompt. A completed switch updates that
provider's prompt with the new account's measured quota.

Linked Codex logins can also renew and remeasure during `rotate --apply`. The
saved account records must stay unchanged, and every changed credential must
have its own matching live observation before the switch is applied. A concurrent
token change in another account still stops activation.

#### Automatic saved-account rotation

Continuous monitors can change caut's saved default when the active account
crosses a configured threshold or measured history predicts imminent exhaustion.
Enable each provider explicitly and monitor its saved accounts with `--all-accounts`:

```toml
[auto_switch.providers.codex]
enabled = true
threshold_percent = 90
minimum_remaining_percent = 20
cooldown_seconds = 600
max_switches_per_hour = 5
# Optional: also rotate when measured exhaustion is within 30 minutes.
forecast_minutes = 30
```

```bash
caut usage --provider codex --all-accounts --watch
caut daemon start --provider codex --all-accounts
caut switch log --provider codex --since 24h --json
```

Watch mode, direct dashboards and the daemon reuse their admitted provider
measurements. A healthy active account stays selected. After a threshold is
reached, a replacement needs at least the configured headroom across its measured
limits, must allow ordinary requests, and must have fresh, uncached, reset-valid
evidence tied to its exact saved credential. Failed sibling requests or provider
rate limits prevent an automatic switch. Offline, CLI/local-source and native
login monitoring cannot authorize a saved-account change. Native CLI login files
remain independent of caut's saved default.

`forecast_minutes` accepts 1–1440 minutes and is disabled when omitted. Forecast
rotation requires a measured trend from the exact saved account, a known future
reset, and predicted exhaustion before that reset. It considers session, weekly,
tertiary, named model limits and capped spending. Window-pace estimates, cached
observations and incomplete or corrupt history cannot authorize a forecast switch.
The replacement must have enough current headroom and measured forecasts for
every reported constraint that establish it will last beyond the chosen horizon.

Action forecasts use up to 512 complete observations from the previous six hours.
A change of source or observed account identity breaks the historical series.
The prediction retains its original observation time and absolute exhaustion time
when rechecked. A newer committed observation invalidates a pending switch.
Fixed-threshold rotation can still use fresh quota measurements
without historical forecasts; when forecast checking is enabled, measured
imminent exhaustion also disqualifies a replacement for a threshold switch.

Before changing the selection, caut rechecks policy, credentials, the active
account and quota validity under the token-file writer lock. Successful manual
and automatic rotations count toward the persisted cooldown and hourly cap.
Pending, future-dated or inconsistent switch outcomes block automation until
they are resolved; `caut switch log` shows the evidence. Configuration and quota
evidence must remain valid through the commit. Contended token storage causes a
blocked attempt and a later retry, keeping monitor requests responsive.

Thresholds must be 1–100%, and `minimum_remaining_percent` must be greater than
`100 - threshold_percent` and at most 100%. Cooldowns accept 1–86400 seconds and
hourly caps accept 1–60 switches. Automatic selection is disabled by default.
Kiro and Vertex AI are excluded because their quota scopes cannot establish
safe saved-account rotation with the current observation identity contract.
Monitor logs describe changes and blocking conditions; daemon `/health` includes
an `autoSwitch` outcome per configured provider. Forecast switches record
`trigger: "forecast"` and a `quota.forecast` object in `caut switch log --json`,
including the triggering limit, observed utilization and velocity, observation
time, predicted exhaustion, reset and configured horizon. Threshold crossings
retain `trigger: "threshold"`.

Claude's OAuth quota endpoint does not identify the account. Usage fetched with
a selected token account, environment token or standalone caut keyring token
therefore leaves email and organization unknown instead of borrowing another
local login's identity. The selected account label is still preserved.

### `caut switch log`

Inspect account selections and confirmed native login transitions:

```bash
caut switch log --provider codex --since 7d --json
caut switch log --since 24h --limit 20 --format md
```

Saved-account activation through `token-accounts add/use/remove`, applied quota
rotation and MCP switching records an audit event when the selection changes.
Failed selection attempts are recorded too. `caut_default` events identify
changes to caut's saved selection; `native_login` events identify login changes
confirmed by a subsequent usage observation. The two account-ID namespaces stay
separate, and creating an audit event does not invent an observed account.

Saved-account changes record their intent before writing the token file and
then finalize as `succeeded` or `failed`. An interrupted operation remains
`pending`, meaning its outcome is unconfirmed. If the intent cannot be recorded,
the selection is left unchanged. Re-selecting the active account does not add a
switch. Events include the origin, account IDs and labels, fixed failure codes,
and measured headroom for quota-based rotation; credential contents and raw
provider errors are excluded. Viewing the log is read-only and also works with
older databases that only contain native switch history. `--since` accepts
durations, RFC3339 timestamps, or UTC dates.

### `caut serve` and `caut query`

Run a local HTTP server that refreshes usage on a timer and when watched credential
files change. It runs in the foreground and listens on `127.0.0.1:19485` by default.

Use `caut daemon` to keep the same collector running after the launching command
returns. Startup waits for the listener and reports the assigned port.

```bash
caut daemon start --provider both --interval 60
caut daemon status --json
caut daemon logs --lines 20
caut daemon stop
```

Alongside quota polling, the daemon captures native token receipts for the
selected Claude, Codex and Gemini providers. Capture starts immediately and
repeats after the configured interval following each completed scan. It runs
independently of report requests, budget configuration, provider logins and
custom model pricing. Each batch scans the selected sources without overlapping
another background batch; a slow filesystem does not queue more scans or delay
daemon shutdown.

`caut query health` includes `localCollection` with the collection status,
timestamps and per-provider counts. `lastSuccessAt` records confirmed archive
persistence; `idle` means no receipts have been retained for that source yet.
Partial coverage can still preserve the readable receipts, and fixed problem
codes distinguish incomplete sources, unavailable history and worker failures.
`sourceFiles` counts currently discovered files; session and response counts
describe known live and retained usage, including earlier scans. Coverage
warnings identify evidence that could not be retained or may be incomplete.

Add `--all-accounts` to `caut daemon start` or `caut serve` to refresh every
saved token account of the selected providers. Providers with no saved accounts
use their local credentials. For example, `caut daemon start --provider both
--all-accounts` monitors the saved Codex and Claude accounts. Each account keeps
its own history, forecasts, cached observations, and prompt entry. An invalid
credential appears in the response errors while successful accounts keep updating.
Registry edits and changes to linked Claude, Codex or Gemini native credentials
wake the monitor before its next polling interval. The monitor watches the selected
profile files and checks their metadata every two seconds to recover missed events,
atomic replacements and recreated directories. Changes to unrelated ambient logins
or native UI metadata do not force usage API calls. Removed or replaced accounts
retire their live observations; a response obtained with an obsolete credential
is discarded before it can update history or caches.

Provider cooldowns apply to the whole provider and survive credential changes.
A queued rate-limit response establishes its `Retry-After` delay before a
replacement account can be admitted, while other providers continue polling.

The default monitor uses `caut-server.json` in caut's data directory. Supply the
same `--pid-file PATH` to each command to manage a separate instance. Logs from
background starts append to `PATH.log`. Stop requests are local to the discovery
file and target one running instance, including a foreground `caut serve`.

```bash
# Refresh Codex and Claude every 30 seconds; interval must be greater than zero
caut serve --provider both --interval 30

# Run these in another terminal; query prints JSON
caut query usage
caut query accounts
caut query health
caut query budget
```

The REST API accepts both the short paths below and the `/api/v1` prefix. For
example, `/usage/codex` and `/api/v1/usage/codex` return the same response. All
routes use the same authentication and request limits.

| Method | Path | Result |
|--------|------|--------|
| GET | `/usage` or `/usage/{provider}` | Latest cached usage, including every monitored account |
| GET | `/status` or `/status/{provider}` | Last observed provider service status; `null` when unknown |
| GET | `/history` or `/history/{provider}` | Retained observations and daily summaries, with account and time filters |
| GET | `/report` | Native usage and API cost comparisons for calendar or custom periods |
| GET | `/alerts` | Durable quota or budget detections, with exact filters and cursor pagination |
| POST | `/usage/{provider}/refresh` | Request a refresh through the daemon's polling scheduler |

`/accounts`, `/budget`, `/cost`, `/session`, `/health`, and `/events` also accept
the versioned prefix. Usage, status, history, and accepted refresh responses use
the `caut.v1` envelope with `command`, `data`, `errors`, and `meta`. Usage and
status reads add `fromCache: true` and `lastRefresh`; they preserve observation
timestamps rather than treating an HTTP read as a new measurement. Usage cache
ages advance on each read, and expired observations are marked stale.

```bash
caut query 'usage/codex'
caut query 'status/claude'
```

Request a refresh without waiting for the next interval:

```bash
curl -X POST http://127.0.0.1:19485/api/v1/usage/codex/refresh
```

Add the bearer authorization header when authentication is configured. A `202`
response reports `data[0].status` as `scheduled` or `inFlight`; it acknowledges
pending work, not a successful provider fetch. Read the returned `usageUrl` or
subscribe to `eventsUrl` for results. Requests coalesce with an existing fetch,
preserve credential-switch protections, and respect provider cooldowns. A
provider rate limit returns `429` with `Retry-After`; other open cooldowns return
`503` with the same header. An unavailable or full scheduler returns `503`.
Admission has a five-second deadline, including time spent waiting for server
state; expired requests cannot later start a manual fetch. Without bearer
authentication, browser POST requests must come from the loopback listener's own
origin. CLI requests need no Origin header.

Follow the daemon from another terminal with `caut query events`, or follow a
single provider with `caut query 'events?provider=claude'`. HTTP clients can
open `GET /events` as a Server-Sent Events stream. Each `usage_updated` event
contains the current `providers` and `errors` arrays. The first event supplies
a full snapshot, including on reconnect. Later events replace it when an
observation changes, a credential is invalidated, or a fetch fails. Slow
readers receive the latest state and idle connections receive a keep-alive
every 15 seconds.

Query saved observations or daily summaries through the same listener:

```bash
caut query 'history/claude?days=30&limit=100'
caut query 'history/claude?account=Work%2FTeam%2BOne&days=30'
caut query 'history?resolution=daily&days=30'
```

HTTP clients can use `GET /history` or `GET /history/{provider}`; the
`/api/v1/history` aliases return the same response. These routes share the
server's authentication and request limits. Queries read saved history without
contacting providers or changing the database. If no history database exists,
the response has an empty `data` array and `storageAvailable: false`.

| Parameter | Meaning |
|-----------|---------|
| `provider` | One provider, as an alternative to the provider in the path. |
| `account` | Exact account ID, stable key, email, or label; requires one provider. Ambiguous selectors return an error. URL-encode labels and preserve their case. |
| `days` | UTC calendar days including the current day; defaults to 7, from 1 to 3650. |
| `resolution` | `snapshots` (default) or `daily`. |
| `limit` | Rows per page; defaults to 100, from 1 to 1000. |
| `cursor` | The previous response's `pagination.nextCursor`; keep the same provider, account, days, and resolution. |

Detailed pages are ordered by observation time at millisecond precision, newest
first, with snapshot IDs breaking ties. Each row includes the complete saved quota
observation where available; `usageComplete: false` identifies older records whose original quota
detail was not retained. Daily pages are ordered by provider and UTC date and
include compacted history. Their usage averages are weighted by observation
count, and costs use each account's highest cumulative daily reading. Unknown
measurements remain `null`.

Pagination retains the first page's time window and binds account filters to the
resolved identity. If a label or email selects a different account between pages,
the continuation returns HTTP `409`; restart the query or select the account ID.
Continue until `pagination.hasMore` is false. Every response labels the data as
historical and includes its period; saved observations do not establish current
provider usage.

### Read saved alert detections

`GET /alerts` and `/api/v1/alerts` expose the warnings saved by watch and daemon
monitoring. The same query is available to agents through `caut_alerts`, including
when no daemon is running. These readers do not fetch providers, run detectors,
apply migrations, or send notifications.

```bash
caut query 'alerts?provider=claude&kind=threshold&limit=20'
caut query 'alerts?family=budget&provider=codex&since=2025-11-01&until=2025-11-30'
```

| Parameter | Meaning |
|-----------|---------|
| `family` | `quota` (default) or `budget`; one family per request. |
| `provider` | One provider. Budget queries also include aggregate budgets containing that provider. Omit to read detections across providers, including providers the current daemon does not monitor. |
| `account` | Exact recorded account label, preserving case and punctuation. This is historical text, not a lookup of an account's current identity. URL-encode HTTP labels; pass literal labels to MCP. |
| `kind` | Quota condition, such as `threshold` or `forecast`; unsupported values and use with `family=budget` are rejected. MCP discovery lists the conditions supported by the installed version. |
| `since`, `until` | Inclusive **detection-time** bounds: UTC `YYYY-MM-DD` dates or RFC 3339 timestamps. A date includes its whole UTC day; today's end is capped at the captured request time. Omitted `until` means now; omitted `since` means seven days before that end. Future or reversed bounds are rejected. |
| `limit` | Detections per page, from 1 to 1000; default 100. |
| `cursor` | The preceding `pagination.nextCursor`. Keep family, provider, account, kind and date arguments unchanged; the page size may change. |

The `caut.v1` response has `command: "alerts"`, an array of typed detections in
`data`, and `meta.runtime: "daemon"` or `"mcp"`. Each row has a family-local `id`,
`detectedAt`, and `origin` (`watch` or `daemon`). Quota rows retain their separate
`observedAt` and condition evidence; budget rows retain `eventId`, health,
provider membership and cost or quota details. Internal checkpoint identities
are omitted. The output schema is
[`schemas/alert-history-output.schema.json`](schemas/alert-history-output.schema.json).

Pages are newest first, with IDs breaking timestamp ties. Quota detection time
has millisecond precision; budget detection time preserves nanoseconds. The
cursor fixes the first page's bounds, `asOf` and highest inserted ID, so later
insertions cannot displace or repeat rows during continuation, even if their
detection times are backdated. Each page reads one database snapshot; retention
may remove older events between pages. HTTP and MCP accept each other's cursors
with the same filters.

An absent database returns `storageAvailable: false`; a database predating the
selected alert family returns `tableAvailable: false`. Both return empty data
without creating or upgrading storage. Unreadable storage and invalid saved
documents produce redacted errors. HTTP reads use four bounded native workers;
busy or timed-out reads return `503`, `Retry-After`, and a retryable error code.
MCP shares its bounded local workers. Canceling a request does not free capacity
while the underlying read is still running.

These responses always have `live: false`. A saved detection describes the
evidence when a monitor detected the condition. It does not establish current
health or successful notification delivery, and an empty page cannot establish
that no condition occurred while monitoring was stopped.

To require authentication, put a bearer token in a private file and pass the
same file to the server and client:

```bash
caut serve --api-token-file ./caut-api-token
caut query usage --api-token-file ./caut-api-token

# Background alternative to serve:
caut daemon start --api-token-file ./caut-api-token
caut query health --api-token-file ./caut-api-token
```

`CAUT_API_TOKEN` supplies the token when `--api-token-file` is absent; an explicit
file takes precedence. All HTTP routes, including `/health`, then require
`Authorization: Bearer <token>`. Empty or invalid configured tokens are errors.
Binding to a non-loopback address, such as `--bind 0.0.0.0`, requires a token.
Unauthenticated loopback access accepts `localhost` or loopback IP hostnames.
The built-in listener uses HTTP; use a protected tunnel or TLS proxy for remote
access. `caut query` sends the token as a header and does not follow redirects.

All HTTP routes share a request budget per connection IP address, including
requests with missing or invalid authentication. The defaults allow 100 requests
per minute with a burst of 20. Configure the monitor at startup with:

```toml
[api.rate_limit]
enabled = true
requests_per_minute = 100
burst = 20
max_clients = 4096
```

Exhausted budgets return HTTP `429` with a `Retry-After` header and a JSON retry
delay. Reconnecting does not reset the budget. Forwarded-address headers are
ignored, so clients behind a reverse proxy share the proxy's budget. Client
tracking is bounded; when full, new addresses receive `429` until an idle entry
can expire without restoring unearned capacity. Set `enabled = false` to disable
limiting for a trusted deployment. This is an IP-based budget for the current
shared-token server, not separate quotas for individual API keys.

The server follows installed provider logins, even when caut has saved active
token accounts. `/usage` returns the latest refresh; `/accounts` returns the most
recent stored observation of each identified account, including accounts used
earlier. Check each observation's timestamp: inactive accounts are not continuously
polled. A verified credential scope can identify observations even when the
provider supplies no email or organization; the public account uses an observed
UUID and keeps those identity fields empty. Observations without any usable
identity or verified scope are omitted from `/accounts`. `/health`
reports startup/degraded status, refresh times, error counts, and credential watch counts.
`/cost` and `/session` expose local reports for the daemon's selected providers,
including Gemini. Transcript scanning and serialization run on bounded blocking
workers; concurrent readers share a refresh. Reports are cached for the refresh
interval (clamped to 1–60 seconds), and successful stale reports may be served
for up to five minutes while a refresh runs. `Age`, `X-Caut-Report-Cache`,
`X-Caut-Report-TTL-Seconds` and `X-Caut-Report-Refresh` describe freshness.
A cold report that takes more than ten seconds returns `503` with `Retry-After: 1`;
changing the selected providers invalidates all local reports and retires old scans.

`/report` and `/api/v1/report` expose the same comparisons and coverage evidence
as `caut report`. Omit `provider` to include the daemon's monitored native-log
providers. An explicit `claude`, `codex`, `gemini`, `both`, or `all` selection must
be entirely monitored by that daemon; otherwise the endpoint returns `404`.
`period=week` is the default; use `period=month` or a custom `since` with optional
`until`. Dates, timestamp boundaries and the `limit` range (1–1000, default 20)
match the CLI. Conflicting, duplicate, unknown or invalid parameters return `400`
before starting a scan; this endpoint accepts only `GET`.

```bash
caut query 'report?period=month'
caut query 'report?provider=claude&since=2026-10-01&until=2026-10-31&limit=10'
```

Period reports share the bounded local worker pool and retain one cached request
at a time. Only identical provider/range/limit requests reuse that result, and a
UTC date change invalidates it. The response's `asOf` and `generatedAt` retain
the captured scan time; repeated reads of an open-ended range do not advance its
end until the next scan. The same age/TTL headers and ten-second preparation
deadline apply. Requests for another range never receive the preceding range's
body, including while a scan is still running.

`caut query` discovers the
listener's port automatically, including ports assigned by `--port 0`. Use
`caut query health --pid-file PATH` for a separate monitor or supply `--host`
or `--port` for a direct connection.

Each provider has an independent circuit breaker. Three consecutive failures open
the circuit; authentication failures and HTTP 429 responses open it immediately.
After a 60-second cooldown, one recovery request is allowed. Failed recovery
requests double the wait, up to 15 minutes, while a provider's `Retry-After` can
extend it further. Healthy providers keep updating, and failed providers retain
cached observations with their original timestamps.

Partial account refreshes also preserve each verified account's freshness. If one
account fails while a sibling account succeeds, the daemon retains the failed
account's existing observation with `cache.reason: "fallback"` and
`cache.fetchError`, while publishing the successful account's live result. The
retained observation keeps its original `updatedAt`, continues aging and carries
no forecasts. Matching uses the verified account scope; a reused display label
cannot attach an earlier login's observations to new credentials.

Credential changes clear observations from the previous login and retry the
affected provider, while preserving any active rate-limit cooldown. `/health`
reports each circuit's state, failures and next retry time. Circuit state lasts
for the current daemon process and resets on restart.

Provider requests complete independently, so a slow provider does not hold up
updates from faster providers. Credential watching continues while requests are
in flight. A login change cancels the affected request; its old results cannot
update history, offline observations or the prompt cache. Other providers keep
their requests and circuit state. An already-received rate-limit response still
sets its retry cooldown even when the login changes before publication.

The shell prompt cache also drops the affected provider when credentials change.
Refreshing one provider retains the others with their original observation times,
so a successful refresh cannot make another provider's old quota appear fresh.

### `caut mcp`

Both `caut mcp` and the standalone `caut-mcp` executable serve the same tools
over stdio. Cargo installs both executables by default. To register the
standalone server with Claude Code, run:

```bash
claude mcp add caut -- caut-mcp
```

The transport is newline-delimited JSON-RPC over stdin/stdout, with logs on stderr.
It runs independently of the HTTP server. Local cost, budget, history, period
report and alert queries, stored-resource reads and subscription polling run outside the protocol loop, so
slow disks do not prevent pings, cancellation or subscription changes. Up to four
local operations can run at once. A full worker pool returns a retryable busy
error; a local operation has a 30-second response deadline. Cancelling or timing
out a request stops its response, while its native read keeps its worker slot
until it finishes. This prevents repeated cancellations from starting unlimited
scans.

Keep stdin open while awaiting responses. After stdin closes, the server allows
two seconds for pending requests to finish and returns explicit timeout errors
for the rest. Account-selection changes are processed in receive order. Tool
failures retain MCP's `isError` result format; worker failures also include
`errorCode` and `retryable` fields. The client can discover these tools:

| Tool | Example arguments | Purpose |
|------|-------------------|---------|
| `caut_usage_status` | `{"provider":"zai","account":"team"}` | Fetch quota windows for one account |
| `caut_forecast` | `{"provider":"zai","all_accounts":true}` | Forecast each saved account separately |
| `caut_recommend_account` | `{"provider":"zai","min_remaining_percent":20}` | Find the saved account with the most headroom in its tightest window |
| `caut_switch_account` | `{"provider":"zai","account":"team"}` | Set caut's active token account |
| `caut_cost` | `{"provider":"both"}` | Scan local costs; select `claude`, `codex`, `gemini`, `both`, or `all` |
| `caut_report` | `{"provider":"all","period":"month","limit":20}` | Compare adjacent periods using native receipts and retained history |
| `caut_history` | `{"provider":"claude","account":"Work","days":30,"resolution":"daily"}` | Read saved account observations or daily summaries |
| `caut_account_analytics` | `{"provider":"claude","days":7,"min_remaining":30}` | Compare saved account utilization, rotation outcomes and candidates with enough observed headroom |
| `caut_alerts` | `{"family":"quota","provider":"claude","kind":"threshold","limit":20}` | Read durable detections with filter-bound cursor pagination |
| `caut_budget` | `{"provider":"claude"}` | Check calendar spending limits and each account’s daily or weekly quota thresholds |

`caut_account_analytics` returns the same report as `caut accounts analytics --json`.
It reads the local registry and history, including native logins. Select an account
by exact registry ID, email or label. Passing `scope` selects an exact model
quota, for example a Gemini model. Consumption is measured in percentage points
between comparable observations. Candidate accounts require a fresh observation
and live validation before switching. The report includes its scan limits and
truncation flags.

Call `caut_report` with `{}` for the last completed UTC week compared with its
predecessor, using Claude and Codex. `provider: "all"` adds Gemini. Calendar
`period` accepts `week` or `month`; alternatively provide `since` and optional
`until`, using the same UTC dates or offset-bearing timestamps as the CLI.
The tool returns the same `caut.v1` report envelope with `meta.runtime: "mcp"`,
including both periods, breakdowns, unpriced usage and incomplete source coverage.
Unknown or incomplete usage remains a successful report with explicit evidence
limits. Invalid arguments return a tool error before any native scan. The tool
uses the existing bounded local workers and does not require a daemon or provider
API request.

For repeated status reads, `caut_usage_status` can reuse the running local
monitor's observations:

```json
{"provider":"zai","all_accounts":true,"prefer_daemon":true}
```

Reuse requires a fresh observation that matches the selected account,
credentials, source policy and provider endpoint. Results retain their original
`updatedAt`, include `cache.reason: "daemon"` and `cache.ageSeconds`, and report
their origin through `retrieval.origin` (`daemon`, `direct`, `mixed`, or
`offline`) and per-provider retrieval details. Repeated daemon reads do not call
provider APIs or create new history samples. Cached observations omit forecasts.

Unavailable, stale or uncovered observations fall back to normal collection for
that provider. Known monitor failures remain visible; monitor throttling and
provider cooldowns do not trigger an extra provider request. Local reads have a
one-second deadline and accept only the registered monitor's loopback address.
Omitting `prefer_daemon` keeps direct collection. With `offline: true`, no
monitor or provider HTTP request occurs. Recommendation, switching and forecast
tools retain their existing verification behavior.

Call `caut_history` with `{}` for the last seven UTC calendar days of saved
observations across providers. It uses the same read-only history reader as the
HTTP API, including compacted daily summaries, bounded pages, complete saved
quota detail, and account identity checks. No daemon or provider requests are
required. Account selectors are literal strings here: pass `Work/Team+One`
without URL encoding. An account filter requires one provider.

The optional `days` (1–3650), `limit` (1–1000), `resolution`
(`snapshots` or `daily`), and `cursor` arguments match the HTTP history
query. Continue with `pagination.nextCursor`, keeping the provider, account,
days, and resolution unchanged. A reassigned label returns a tool error with
instructions to restart pagination; selecting the registry account ID avoids
label changes. Responses include their fixed period, `live: false`,
`storageAvailable`, and `meta.runtime: "mcp"`.

Call `caut_budget` with `{}` to inspect the default budget selection. It reads
the same `CAUT_BUDGETS` or configuration-directory `budgets.toml` as
`caut budget`. Its structured result includes `checkPasses`, the decision from
`caut budget --check`, plus reconciled costs, per-account quota observations
and coverage. An exceeded threshold, missing evidence or an unconfigured
budget returns a report with `checkPasses: false`.

Usage and forecast tools accept `account` for a single provider, or
`all_accounts: true` with a single provider, `both`, `all`, or the configured
provider selection. Forecasts use each account's recent history within the current quota
window, excluding resets and usage discontinuities. Without usable history they
can report window pace or insufficient data. Recommendations exclude exhausted
accounts and accounts without known quota; switching requires a separate tool
call. The `caut://providers` resource describes provider metadata.

Forecast results also include `scopedForecasts` for model-specific allowances and
`providerCostForecast` for spending caps. These use complete observations from
the selected account, keeping different models, resets, currencies, caps and
billing periods separate. An ambiguous account or malformed stored observation
is reported through `historyError` on the live tool instead of borrowing another
account's history.

Spending forecasts use the cost counter's own `updatedAt` as `forecastAsOf`, which
can precede the enclosing usage observation. Repeated polls of the same cost
counter do not create extra samples. A label such as "Monthly" does not imply a
period length; uncapped spending has no exhaustion estimate. Each added forecast
includes a sample count and an explicit reason when evidence is insufficient.
Cached live observations suppress these forecasts. Stored-resource estimates
remain evaluated at the observation time.

Clients can also read stored state through MCP resources without making provider
requests. `resources/templates/list` advertises these URI templates:

| Resource URI | Contents |
|--------------|----------|
| `caut://status/{provider}` | Latest stored quota windows, model-specific allowances and spending limits for each identified account |
| `caut://accounts/{provider}` | Configured account labels/defaults and observed account IDs; no credentials |
| `caut://forecast/{provider}/{account}` | Forecast from that account's stored history, evaluated at its last observation |

For example, read `caut://status/codex`, then use an `accountId` or
`forecastUri` from `caut://accounts/codex`. Forecast selectors also accept an
unambiguous account label or email; percent-encode the account URI segment.

Stored status and forecasts include observation timestamps, age and staleness.
They are marked `live: false`; forecasts use `forecastAsOf` rather than treating
old observations as current samples. A missing history database yields empty
status/account history and is not created by a resource read. Capture usage with
the CLI or daemon first to populate history.

New observations retain the full provider snapshot, including model-specific
quotas, spending limits, reset descriptions and plan metadata. Stored account
health includes scoped allowances and spending limits, so an exhausted model
quota remains visible even when the session window has room. MCP responses mark
these observations with `usageComplete: true`. Older records remain available
with `usageComplete: false` and explicit partial quota coverage; they can prove
exhaustion but cannot establish that the whole account is healthy. The daemon's
`/accounts` response includes the full `usage` and a `usage_complete` flag.

Clients may call `resources/subscribe` or `resources/unsubscribe` with a resource
`uri`. The stdio server emits `notifications/resources/updated` when the
underlying stored data or its availability changes. Changes in the age counter
alone do not trigger notifications.

### Global Options

```
--format <human|json|md>  Output format (built-in default: human)
--json                    Shorthand for --format json
--pretty                  Pretty-print JSON
--no-color                Disable colored output
--log-level <LEVEL>       Log level (trace|debug|info|warn|error)
--json-output             Emit JSONL logs to stderr
-v, --verbose             Enable debug logging
```

Report commands resolve output defaults in this order: explicit CLI options,
`CAUT_FORMAT` / `CAUT_PRETTY` / `CAUT_NO_COLOR`, the main config's `[output]`
section, then built-in defaults. Explicit `--format human` overrides an
environment or file preference for JSON. `--json` and the `--codexbar`
compatibility option force JSON even when another format is configured.

Boolean environment values accept `1` / `true` / `yes` / `on` and
`0` / `false` / `no` / `off`, case-insensitively. For example,
`CAUT_PRETTY=false` overrides `pretty = true`, and `CAUT_NO_COLOR=false`
overrides `color = false`. `--no-color` and the presence of `NO_COLOR` still
disable color; terminal detection also applies.

Command errors use the same resolved format, pretty-printing and color settings.
If the main config cannot be read or parsed, error formatting falls back to the
available CLI and environment settings. Output defaults do not change MCP,
prompt/statusline, daemon-query or export protocols. Quickstart and recovery
commands such as `config path`, `config init` and `doctor` remain available to
diagnose or replace a malformed main config.

---

## Diagnosing provider setup

`caut doctor --provider kimi --json` checks the inputs caut can use to read that
provider's quota. Use `--provider all` to inspect every provider. API and web
providers can use their active token account or their normal local credential
sources. Amp requires the `amp` executable. Antigravity and JetBrains are checked
by reading the quota data their local integrations actually supplied.

Doctor runs passively. A configured credential, an installed CLI or a readable
quota capture establishes local setup. The `apiReachable` check is skipped
because doctor does not contact the provider. To verify live access for an API
provider, run `caut usage --provider kimi --source api --json`. JSON retains the
existing `authenticated` field for the quota-source check and names its evidence
in the check details.

Doctor also checks local monitoring and history storage. Use `--local` to run
these checks without inspecting provider setups:

```bash
caut doctor --local --json
caut doctor --local --pid-file /path/to/monitor.json --api-token-file /path/to/api-token
```

History checks open SQLite read-only, run a full integrity check including index
contents, verify the migration ledger and expected tables, columns and indexes,
and detect orphaned or cross-provider account links. The integrity scan uses the
same diagnostic timeout as the other SQLite checks. Older valid schemas are
reported as awaiting migration; doctor
does not migrate, prune or repair them. Missing history and an optional monitor
that has never been started are skipped. A stale discovery file, inaccessible
health endpoint, failed monitor authentication, collection errors or stalled
refreshes require attention. `--timeout` bounds SQLite scans and monitor HTTP
requests as well as provider checks. Human, Markdown and JSON output include the
local checks (`systemChecks` in JSON), and local problems produce a nonzero exit
status suitable for scripts.

## Supported Providers

| Provider | CLI Name | Source Types | Features |
|----------|----------|--------------|----------|
| **Codex** | `codex` | oauth, web, cli | Session, weekly, credits |
| **Claude** | `claude` | oauth, web, cli, local | Chat, weekly, opus tier; explicit status line captures |
| **Gemini** | `gemini` | oauth | Pro, Flash, Flash Lite and model-specific quotas |
| **Cursor** | `cursor` | web | Monthly and weekly allowances, legacy request quotas, on-demand spending |
| **Copilot** | `copilot` | api | Premium requests/credits, chat and completions |
| **z.ai** | `zai` | api | Five-hour, weekly and monthly MCP allowances |
| **MiniMax** | `minimax` | api | Five-hour, weekly and model/service quotas |
| **Kimi** | `kimi` | api | Five-hour, weekly and monthly quotas; extra-usage spending |
| **Kimi K2 (Kimrel)** | `kimik2` | api | Prepaid wallet balance. Set `KIMREL_API_KEY`, `KIMI_K2_API_KEY`, or select a Kimrel token account. |
| **Kiro** | `kiro` | cli | Session limits |
| **Vertex AI** | `vertexai` | oauth | Measured project allocation and rate-v2 quotas |
| **JetBrains AI** | `jetbrains` | local | Local file |
| **Antigravity** | `antigravity` | local | Per-bucket quotas and resets from the CLI status line hook |
| **OpenCode Go** | `opencode` | api | Five-hour, weekly, and monthly Go usage with reset times. Set `OPENCODE_GO_API_KEY` or select a Go API key from token accounts. |
| **Factory / Droid** | `factory` | api | Standard and Droid Core five-hour, seven-day and thirty-day quotas, plus prepaid USD when reported |
| **Amp** | `amp` | cli | Amp Free daily usage, personal and workspace USD balances |

Amp uses the installed `amp usage` command. An explicit token account supplies
`AMP_API_KEY` to the child CLI process. Otherwise Amp uses its active login.
The daily Free allowance reports its remaining percentage and daily cadence.
Each personal or workspace USD balance appears separately in `usage.balances`.
The CLI reports remaining funds without a spending cap or exact daily reset time.

All 16 providers in this table have a usage fetcher. Each row lists the supported
source and the measurements it can report.

---

## Data Sources

caut uses multiple strategies to fetch usage data:

| Source | How it works | Platform |
|--------|--------------|----------|
| **CLI** | Invokes provider CLI via PTY | All |
| **Web** | Uses supplied session cookies; discovery varies by provider | All |
| **OAuth** | Uses stored tokens | All |
| **API** | Direct API calls | All |
| **Local** | Scans local JSONL logs | All |

Strategy order depends on the provider. `--source auto` follows its fetch plan;
use `--source` to select a specific supported source.

---

## Configuration

### Config File Location

| Platform | Path |
|----------|------|
| macOS | `~/Library/Application Support/com.steipete.caut/config.toml` |
| Linux | `~/.config/caut/config.toml` |
| Windows | `%APPDATA%\steipete\caut\config\config.toml` |

Linux follows the XDG base directories when set. These environment variables
override the corresponding application directories on every platform:

| Variable | Directory contents |
|----------|--------------------|
| `CAUT_CONFIG_DIR` | `config.toml`, `token-accounts.json`, default `budgets.toml` |
| `CAUT_CACHE_DIR` | Usage, cost, dashboard and shell-prompt caches |
| `CAUT_DATA_DIR` | `usage-history.sqlite` and default daemon discovery/log files |

Each nonempty override is the exact directory to use; caut does not append a
`caut` suffix. Empty directory overrides use the platform default.
`CAUT_CONFIG` selects the main TOML **file** and takes precedence over
`CAUT_CONFIG_DIR/config.toml`. It does not relocate token accounts, budgets,
caches or history. For example, `CAUT_CONFIG=./monitor.toml caut serve` uses that
file while retaining the configured storage directories.

### Import CodexBar provider preferences

```bash
caut config import codexbar
caut config import codexbar --file ./config.json --json
```

The importer reads `CODEXBAR_CONFIG`, then the CodexBar XDG or legacy JSON
location. It transfers the order and enabled state of supported providers.
CodexBar's `opencodego` maps to caut's `opencode`. The separate Zen service
is skipped. When every imported provider is disabled, an explicit
`caut usage --provider <name>` still works. The JSON report lists the enabled
and disabled providers and counts unsupported entries.

On macOS, when the JSON file is absent, caut also supports legacy CodexBar
UserDefaults provider toggles and reset-time preferences. In human usage
output, `[display] reset_time = "absolute"` shows reset timestamps in UTC.
Import updates the native TOML in place, preserving unrelated settings and
comments. It copies no accounts, keys, cookies, hooks or source overrides.

### Example Config

```toml
[general]
timeout_seconds = 30
include_status = false

# Output preferences
[output]
format = "human"
color = true

[providers]
default_providers = ["codex", "claude"]

[providers.gemini]
enabled = true

[storage]
retention = "unlimited"
# retention = 365      # Alternatively, expire history older than one year
# max_size_mb = 512    # Optional database size cap

[storage.compaction]
enabled = false
raw_retention_days = 90
```

History, including observed local usage receipts, is retained indefinitely by
default. `caut history stats` reports the
effective policy, and `caut history prune --dry-run` previews cleanup. The same
policy is applied to CLI, watch, dashboard, daemon and MCP collection. Compaction
is opt-in and operates on complete UTC days; the current daily-summary schema
cannot safely combine multiple accounts or late samples, so those cases preserve
the raw records and report an error instead of discarding them.

Explicit age or size limits also expire retained session receipts. `caut history
prune --dry-run` includes the planned receipt count (`sessionReceiptsDeleted` in
JSON). Quota snapshot compaction preserves daily quota summaries; expired token
receipts are removed rather than converted into fixed-price cost summaries.
Reports retain a coverage warning after receipts expire, so pruned history cannot
silently become a complete zero-cost period. Current native logs remain readable.

### Restricting provider sources

Each provider can have a nonempty strategy allowlist. Use full strategy IDs or
names without the provider prefix:

```toml
[providers.claude]
strategies = ["oauth", "cli-pty"]

[providers.codex]
strategies = ["codex-oauth"]
```

The provider's normal fallback order is preserved; array order does not change
it, and duplicate aliases run only once. Invalid names produce a configuration
error listing the provider's supported strategies. Use `enabled = false` to
disable a provider instead of an empty allowlist.

`--source` selects from the permitted strategies. For example, the Codex policy
above rejects `--source cli` and prevents implicit CLI credential renewal after
an OAuth failure. Doctor checks also skip disabled sources. Claude's `statusline`
strategy still requires `--source local`; adding it to an allowlist does not make
it an automatic fallback.

For Kiro, `strategies = ["cli"]` also skips the CLI's optional direct API
enrichment. Its displayed quota then comes entirely from the CLI report.

Offline and failure-fallback caches are scoped to the effective source policy.
Changing that policy requires a fresh observation before cached usage can be
returned; equivalent full and short names share the same cache scope.

A running daemon checks for changed source policies and endpoints before
refreshing and before publishing completed requests. It discards affected
current observations and outdated in-flight results while retaining account
history and provider cooldowns. Invalid configuration clears current usage and
reports the error; correcting it allows collection to resume without a restart.
Watch mode and direct dashboards also reject a refresh whose source policy
changed in flight, including native providers without cacheable credentials.

### Token Accounts

Multi-account support uses `token-accounts.json`:

```json
{
  "version": 1,
  "providers": {
    "claude": {
      "accounts": [
        {
          "id": "uuid-here",
          "label": "personal",
          "token": "sk-ant-...",
          "addedAt": 1704067200
        }
      ],
      "activeIndex": 0
    }
  }
}
```

---

## JSON Output Schema

### Schema Version

The native `usage --json` and `cost --json` responses include `schemaVersion: "caut.v1"`.

### CodexBar-compatible JSON

Use `caut usage --provider codex --codexbar` or `caut cost --provider both --codexbar`
to write one JSON array to stdout. Add `--pretty` for indentation. Usage entries
include all three quota windows, with JSON `null` for unavailable windows, and
include account identity fields both inside `usage.identity` and beside the windows.
Cost entries use `sessionCostUSD`, `last30DaysCostUSD`, and `totalCost` on daily
and total rows. A missing price leaves the affected dollar totals absent. Token
counts, model names and individually priced models remain available.

The same account selection, data sources and cache rules apply in both formats.
Cached entries retain their source and observation timestamp and add a `cache`
object with age, staleness and reason. Model-scoped windows and separate prepaid
balances use the optional `usage.scoped` and `usage.balances` extensions. Errors
and incomplete-price notices go to stderr. Native ledger events and daily dashboard
rows lack the service-level credit amounts that CodexBar expects. Their compatible
arrays stay empty, and native `--json` retains the original rows. A live fetch failure returns a nonzero
exit code even when a prior observation is available. The compatibility array is
for single reports. Watch mode and forecasts use the native format.

### Usage Response

```json
{
  "schemaVersion": "caut.v1",
  "generatedAt": "2026-01-18T12:00:00Z",
  "command": "usage",
  "data": [
    {
      "provider": "codex",
      "account": "user@example.com",
      "version": "0.6.0",
      "source": "openai-web",
      "status": {
        "indicator": "none",
        "description": "Operational",
        "updatedAt": "2026-01-18T11:00:00Z",
        "url": "https://status.openai.com"
      },
      "usage": {
        "primary": {
          "usedPercent": 28.0,
          "remainingPercent": 72.0,
          "windowMinutes": 180,
          "resetsAt": "2026-01-18T14:15:00Z"
        },
        "secondary": {
          "usedPercent": 59.0,
          "remainingPercent": 41.0,
          "windowMinutes": 10080,
          "resetsAt": "2026-01-24T09:00:00Z"
        },
        "tertiary": null,
        "updatedAt": "2026-01-18T12:00:00Z",
        "identity": {
          "accountEmail": "user@example.com",
          "loginMethod": "google"
        }
      },
      "credits": {
        "remaining": 112.4,
        "events": [],
        "updatedAt": "2026-01-18T12:00:00Z"
      }
    }
  ],
  "errors": [],
  "meta": {
    "format": "json",
    "runtime": "cli"
  }
}
```

### Cost Response

```json
{
  "schemaVersion": "caut.v1",
  "generatedAt": "2026-01-18T12:00:00Z",
  "command": "cost",
  "data": [
    {
      "provider": "claude",
      "source": "local",
      "updatedAt": "2026-01-18T12:00:00Z",
      "sessionCostUSD": 2.45,
      "sessionTokens": 124500,
      "last30DaysCostUSD": 47.82,
      "last30DaysTokens": 2400000,
      "daily": [
        {
          "date": "2026-01-18",
          "totalTokens": 124500,
          "totalCost": 2.45,
          "modelsUsed": ["claude-3-opus", "claude-3-sonnet"]
        }
      ],
      "totals": {
        "inputTokens": 1800000,
        "outputTokens": 600000,
        "totalTokens": 2400000,
        "totalCost": 47.82
      }
    }
  ],
  "errors": [],
  "meta": {
    "format": "json",
    "runtime": "cli"
  }
}
```

---

## Architecture

```
┌──────────────────────────────────────────────────────────────┐
│                         CLI Entry                             │
│                        (src/main.rs)                          │
└──────────────────────────┬───────────────────────────────────┘
                           │
              ┌────────────┴────────────┐
              │                         │
              ▼                         ▼
    ┌─────────────────┐       ┌─────────────────┐
    │  Usage Command  │       │  Cost Command   │
    │ (cli/usage.rs)  │       │  (cli/cost.rs)  │
    └────────┬────────┘       └────────┬────────┘
             │                         │
             └──────────┬──────────────┘
                        │
                        ▼
    ┌──────────────────────────────────────────────────────────┐
    │                   Provider Registry                       │
    │                  (core/provider.rs)                       │
    │  ┌─────────┐ ┌─────────┐ ┌─────────┐ ┌─────────┐        │
    │  │  Codex  │ │ Claude  │ │ Gemini  │ │   ...   │        │
    │  └────┬────┘ └────┬────┘ └────┬────┘ └────┬────┘        │
    └───────┼───────────┼───────────┼───────────┼─────────────┘
            │           │           │           │
            └─────┬─────┴─────┬─────┴─────┬─────┘
                  │           │           │
                  ▼           ▼           ▼
    ┌─────────────────────────────────────────────────────────┐
    │                    Fetch Strategies                      │
    │                   (core/fetch_plan.rs)                   │
    │                                                          │
    │  ┌──────────┐  ┌──────────┐  ┌──────────┐  ┌─────────┐ │
    │  │   CLI    │  │   Web    │  │  OAuth   │  │   API   │ │
    │  │  (PTY)   │  │ (cookies)│  │ (tokens) │  │ (keys)  │ │
    │  └──────────┘  └──────────┘  └──────────┘  └─────────┘ │
    └─────────────────────────────────────────────────────────┘
                              │
                              ▼
    ┌─────────────────────────────────────────────────────────┐
    │                      Renderers                           │
    │                    (render/*.rs)                         │
    │                                                          │
    │  ┌──────────────────┐    ┌──────────────────┐           │
    │  │   Human Mode     │    │   Robot Mode     │           │
    │  │   (rich_rust)    │    │   (JSON/MD)      │           │
    │  └──────────────────┘    └──────────────────┘           │
    └─────────────────────────────────────────────────────────┘
```

---

## Exit Codes

| Code | Meaning | Example |
|------|---------|---------|
| `0` | Success | Normal operation |
| `1` | General error | Network failure, I/O error |
| `2` | Binary not found | Provider CLI not installed |
| `3` | Parse/config error | Invalid arguments, bad JSON |
| `4` | Timeout | Web fetch exceeded limit |

---

## Performance

caut is designed for **fast startup** and **minimal resource usage**:

| Metric | Value |
|--------|-------|
| Binary size | ~3MB (release, stripped) |
| Startup time | ~10ms |
| Memory usage | ~10MB peak |
| First response | <500ms (cached) |

Release builds use aggressive optimization:

```toml
[profile.release]
opt-level = "z"     # Optimize for size
lto = true          # Link-time optimization
codegen-units = 1   # Better optimization
panic = "abort"     # Smaller binary
strip = true        # Remove symbols
```

---

## Troubleshooting

### "Provider CLI not found" (Exit 2)

The provider's CLI tool isn't installed or not in PATH.

```bash
# Check if codex is installed
which codex

# Check if claude is installed
which claude
```

### "No available fetch strategy" (Exit 3)

No data source is available for the provider:

- **Web source**: Requires browser cookies (macOS only)
- **CLI source**: Requires provider CLI installed
- **OAuth source**: Requires token configuration

Try specifying a source: `caut usage --source cli`

### "Request timeout" (Exit 4)

Web fetch took too long. Increase timeout:

```bash
caut usage --web-timeout 60
```

### Colors not showing

TTY detection may fail in some terminals:

```bash
# Force colors
TERM=xterm-256color caut usage

# Or disable if corrupted
caut usage --no-color
```

### Cache issues

Force refresh cached data:

```bash
caut cost --refresh
```

---

## Limitations

| Limitation | Workaround |
|------------|------------|
| **No GUI** | Use [CodexBar](https://github.com/steipete/codexbar) for menu bar app |
| **Web sources (macOS only)** | Use CLI or OAuth sources on Linux/Windows |
| **Local cost scanning** | Available for Codex, Claude, and Gemini; other providers expose quota or credit usage |
| **Token account sync** | Manual token management required |

---

## FAQ

### How is this different from CodexBar?

caut is a cross-platform CLI port of CodexBar's core functionality. CodexBar is a macOS-native menu bar app with a GUI. caut runs anywhere Rust compiles.

### Can I use this with my AI agent?

Yes. Use `--json` or `--format md` for structured output. The schema is stable and versioned (`caut.v1`).

### Does it store my credentials?

Token accounts are stored locally in `token-accounts.json`. Passwords/cookies are read from your system keychain or browser profile—never stored by caut.

### How do I add a new provider?

Implement the `FetchStrategy` trait in `src/providers/` and register in the provider registry. See existing providers for examples.

### Why Rust?

- Single static binary, no runtime dependencies
- Cross-platform (macOS, Linux, Windows)
- Memory safety without GC overhead
- Fast startup (~10ms) for CLI tool ergonomics

### Why not just use each provider's API?

Most providers don't expose rate limit data via API. caut uses the same data sources as official dashboards: CLI RPC, browser cookies, and OAuth tokens.

---

## About Contributions

Please don't take this the wrong way, but I do not accept outside contributions for any of my projects. I simply don't have the mental bandwidth to review anything, and it's my name on the thing, so I'm responsible for any problems it causes; thus, the risk-reward is highly asymmetric from my perspective. I'd also have to worry about other "stakeholders," which seems unwise for tools I mostly make for myself for free. Feel free to submit issues, and even PRs if you want to illustrate a proposed fix, but know I won't merge them directly. Instead, I'll have Claude or Codex review submissions via `gh` and independently decide whether and how to address them. Bug reports in particular are welcome. Sorry if this offends, but I want to avoid wasted time and hurt feelings. I understand this isn't in sync with the prevailing open-source ethos that seeks community contributions, but it's the only way I can move at this velocity and keep my sanity.

---

## License

MIT License (with OpenAI/Anthropic Rider). See [LICENSE](LICENSE) for details.

---

## Acknowledgments

- [CodexBar](https://github.com/steipete/codexbar) by Peter Steinberger — the original macOS app this project ports
- [rich_rust](https://crates.io/crates/rich_rust) — Rust port of Python Rich for terminal output
- [clap](https://crates.io/crates/clap) — CLI argument parsing
- [tokio](https://tokio.rs) — async runtime
- [serde](https://serde.rs) — serialization framework
