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
     {"op":"complete","id":N,"before":..,"after":..,"filetype":..,"line_prefix":..,"node":..}
     {"op":"cancel","id":N}
out: {"id":N,"ev":"partial","idx":0,"text":"..."}
     {"id":N,"ev":"done","reason":"ok|none|timeout","items":["..."]}
```

Output is constrained by a strict `response_format` JSON schema
(`{"items": [string]}`); a local lexical pass rejects prose; candidates are
normalised, deduplicated and capped. A second model
(`NVIM_AI_COMPLETE_FALLBACK_MODEL`) is hedged in after 450 ms without content.

## Environment

`OPENAI_BASE_URL`, `OPENAI_API_KEY`, `NVIM_AI_COMPLETE_MODEL` (fallback
`AI_MODEL_FAST`), `NVIM_AI_COMPLETE_FALLBACK_MODEL`.
`HTTPS_PROXY` is honoured, and `SSL_CERT_FILE` is trusted via
`rustls-tls-native-roots`.

## Lua client

The plugin setUp is explicit; no keymaps are installed by the plugin:

```lua
require("nvim-ai-complete").setup({
  bin = "nvim-ai-complete",
  keymaps = {
    trigger = "<S-Tab>",
    accept = "<A-A>",
    next = "<A-]>",
    dismiss = "<A-e>",
  },
})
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
