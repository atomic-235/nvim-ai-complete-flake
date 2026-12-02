# nvim-ai-complete

Inline code completion for Neovim: a long-lived Rust daemon that keeps a warm
HTTP pool to any OpenAI-compatible chat endpoint, plus a thin Lua client that
renders streamed ghost text.

## Packages

| Attribute | Contents |
|---|---|
| `packages.x86_64-linux.default` | static release binary |
| `packages.x86_64-linux.nvim-plugin` | Lua client (`nvim/`) |
| `packages.x86_64-linux.static` | the `rustPlatform` build CI publishes |

`overlays.default` provides `pkgs.nvim-ai-complete` and
`pkgs.nvim-ai-complete-nvim`.

## Daemon protocol

Newline-delimited JSON over stdio:

```
in : {"op":"hello","proto":1}
     {"op":"complete","id":N,"before":..,"after":..,"filetype":..,"line_prefix":..,
      "node":..,"deadline_ms":..,"ttft_ms":..}
     {"op":"calibrate","id":N,"samples":K}
     {"op":"cancel","id":N}
out: {"id":N,"ev":"partial","idx":0,"text":"..."}
     {"id":N,"ev":"done","reason":"ok|none|timeout|error|cancelled","items":["..."],
      "ttft_ms":..,"calibration":{"samples":K,"ttft_p50":..,"ttft_p90":..}}
```

Output is constrained by a strict `response_format` JSON schema
(`{"items": [string]}`); a local lexical pass rejects prose; candidates are
normalised, deduplicated and capped.

Timing is latency-calibrated. `ttft_ms` is the expected time-to-first-token: it
sets when the fallback model (`NVIM_AI_COMPLETE_FALLBACK_MODEL`) is hedged in.
`op":"calibrate"` measures that value (`samples` probes, p50/p90) and persists it
to `$XDG_STATE_HOME/nvim-ai-complete/calibration.json`; the next start uses p50
as the hedge point, and the client raises its request budget to `p90 + 1200ms`
(`deadline_ms` is the floor, 10s the cap).
A timeout that produced no first token reports the budget and names the
recalibration command.

## Environment

`OPENAI_BASE_URL`, `OPENAI_API_KEY`, `NVIM_AI_COMPLETE_MODEL` (fallback
`AI_MODEL_FAST`), `NVIM_AI_COMPLETE_FALLBACK_MODEL`,
`NVIM_AI_COMPLETE_TTFT_MS` (expected time-to-first-token, default 1500).
`HTTPS_PROXY` is honoured, and `SSL_CERT_FILE` is trusted via
`rustls-tls-native-roots`.

## Lua client

The plugin setUp is explicit; no keymaps are installed by the plugin:

```lua
require("nvim-ai-complete").setup({
  bin = "nvim-ai-complete",
  deadline_ms = 4000, -- floor; calibrated p90 extends it (p90 + 1200ms, max 10s)
  ttft_ms = nil,      -- nil = persisted calibration, then the daemon default
  calibrate_samples = 5,
  keymaps = {
    trigger = "<S-Tab>",
    accept = "<A-A>",
    next = "<A-]>",
    dismiss = "<A-e>",
  },
})

After setup, `:NvimAiCompleteCalibrate` measures the endpoint and stores the
result; the timeout notification points at it.
```

## Tests

Rust unit tests (parsing, normalization, prose filter):

```bash
cargo test
```

Client tests run nvim in a real tmux pane (insert mode needs a terminal) against
a scripted Lua mock daemon, covering: manual-only trigger, progress spinner,
streamed partials, accept/next/dismiss, cursor-move cancellation, stale-response
suppression, outcome reporting, and the buffer denylist.

```bash
TEST_DIR="$PWD/tests" nvim --headless -u NONE -c "luafile $PWD/tests/run.lua"
```

Exit code is nonzero on any failure; per-test results land in `tests/results.txt`.
