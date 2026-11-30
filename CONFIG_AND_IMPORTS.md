# `caut` Config & Imports

This document defines `caut`’s **native config format**, defaults, and how the CodexBar import works.
It is part of the port spec and should be treated as source‑of‑truth for CLI behavior.

---

## 1) Config Location & Precedence

### Paths
- **Config file (default):** `~/.config/caut/config.toml`
- **Config dir override:** `CAUT_CONFIG_DIR`
- **Config file override:** `CAUT_CONFIG_PATH` (highest priority)

### Precedence
1. **CLI flags** (always highest priority)
2. **Config file**
3. **Built‑in defaults**

---

## 2) Config File Format (TOML)

### Top‑Level Schema (v1)

```toml
schema_version = "caut.v1"

[providers]
# If set, these lists are authoritative.
enabled = ["codex", "claude"]
disabled = ["cursor", "factory"]

[output]
# Default output for `usage` when no --format or --robot specified.
default_format = "human" # human | json | md
no_color = false
pretty_json = false

[display]
# Countdown or absolute reset display.
reset_time = "countdown" # countdown | absolute

[fetch]
# Global defaults; per‑provider overrides may be added later.
source_mode = "auto" # auto | web | cli | oauth
web_timeout_seconds = 60
```

### Notes
- `providers.enabled` + `providers.disabled` are **optional**.
  - If **both empty**, `caut` uses built‑in defaults (all providers enabled unless excluded by platform).
  - If **either is non‑empty**, the lists are authoritative:
    - `enabled` wins for allow‑list semantics.
    - `disabled` removes entries from `enabled` if both are present.
- `output.default_format` controls **human vs robot defaults** (JSON is robot default; Markdown is optional).
- `display.reset_time` mirrors CodexBar’s `resetTimesShowAbsolute`.
- `fetch.source_mode` is a **default** only; providers may still reject unsupported modes.

---

## 3) Built‑In Defaults

```text
providers.enabled   = []            # means “use builtin provider defaults”
providers.disabled  = []
output.default_format = "human"
output.no_color     = false
output.pretty_json  = false
display.reset_time  = "countdown"
fetch.source_mode   = "auto"
fetch.web_timeout_seconds = 60
```

---

## 4) CodexBar Import

```sh
caut config import codexbar
caut config import codexbar --file /path/to/config.json --json
```

On all platforms, the importer reads CodexBar's version 1 JSON. An explicit
`--file` takes priority over `CODEXBAR_CONFIG`. Otherwise it looks for
`codexbar/config.json` under an absolute `XDG_CONFIG_HOME` (or
`~/.config`), then `~/.codexbar/config.json`. A missing explicit source or
invalid JSON leaves the destination untouched.

Each supported `providers[].id` goes into `[providers].default_providers` in
source order, with its effective toggle in `[providers.<id>].enabled`.
CodexBar enables Codex by default, and appends it when omitted from a
handwritten config. Other supported entries without an explicit toggle are
disabled. Keeping disabled entries in the ordered list lets a future edit turn
them back on in their original position. The `opencodego` ID selects caut's
`opencode` subscription adapter. Unsupported services, including OpenCode Zen
(`opencode`) and Moonshot API (`moonshot`), count as skipped.

When no JSON file exists, macOS also reads the legacy UserDefaults domains
`com.steipete.codexbar` and `com.steipete.codexbar.debug`. The legacy
`providerToggles` dictionary lacks order, so caut uses its provider registry
order. `resetTimesShowAbsolute` maps to `[display].reset_time`
(`absolute` or `countdown`) for human usage output.

The destination is the same TOML used by `caut config path`, including a
`CAUT_CONFIG` file override. The importer merges only recognized preferences
and validates the result before atomic replacement. Accounts, credentials,
service URLs and hook settings are never imported. The source file is read only.

---

## 5) Token Accounts Import (separate from config)

Token accounts are **not** in config; they are stored in a JSON file and handled by:

```
caut token-accounts convert --from codexbar --to caut
```

This preserves multi‑account labels, active index, and provider mapping.

---

## 6) Validation Rules

- `schema_version` must be `caut.v1`.
- `providers.enabled` / `providers.disabled` entries must match known provider IDs.
- `output.default_format` must be `human`, `json`, or `md`.
- `display.reset_time` must be `countdown` or `absolute`.
- `fetch.source_mode` must be `auto`, `web`, `cli`, or `oauth`.

On validation failure: emit a single, clear error and exit `1`.

