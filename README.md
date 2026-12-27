# nvim-matchup-rs

A native Neovim plugin for navigating, selecting and highlighting matching delimiters.
It handles pairs such as `(` and `)`, multi-part blocks such as `if`, `else` and `end`,
and opening and closing tags. It is a Rust port of [vim-matchup](https://github.com/andymass/vim-matchup).

## Install

Use a current stable Rust toolchain, `make` and Neovim 0.11 or newer with LuaJIT.
Run this command in the plugin directory.

```sh
make install
```

This builds the locked release and installs the native module under `lua/` by atomic rename.
Restart any Neovim instance that already loaded the module. Put the plugin and its `after/`
directory on `runtimepath`, as Neovim packages normally do. For an optional package, run
`:packadd nvim-matchup-rs` first. Activate the plugin in your Neovim configuration with

```lua
require('matchup_rs').setup()
```

The optional build helper uses `vim.async` on newer Neovim builds.
`:lua require('matchup_rs.build').build()` starts a background build.
Use `:lua require('matchup_rs.build').build_log()` for its log.

The same release module has been tested on Linux x86-64 with Neovim 0.11.0, 0.12.0,
0.13.0 and 0.14.0-dev (`fccbf6028b`). Some hot paths use version-specific C API
signatures. New development snapshots can change that ABI. Other platforms are unverified.

## Using the plugin

| Keys | Action |
| --- | --- |
| `%` and `g%` | Cycle forward or backward through the matching delimiters |
| `[%` and `]%` | Jump to an unmatched opening or closing delimiter |
| `z%` | Move inside the next block |
| `i%` and `a%` | Select inside or around a pair in visual or operator-pending mode |
| `<C-G>%` | Jump to a match in insert mode |

Use `<Plug>(matchup-Z%)` to bind a normal-mode jump inside the previous block.
The plugin respects existing custom mappings and aliases to its `<Plug>` actions.
It takes over stock matchit mappings and matchparen highlighting during setup.
Disabling a mapping group restores the stock mappings it replaced and leaves later
user overrides intact.

- `:NoMatchParen` clears and disables highlighting. `:DoMatchParen` turns it back on.
- `:MatchupReload` resets the buffer caches and allows timed-out parsers to retry.
- `:MatchupShowTimes` displays the collected timings.

## Configuration

A new `setup` call reapplies defaults and then the given options. Configuration and
runtime state live in Rust. The plugin reads no `g:matchup_*` option globals.

```lua
require('matchup_rs').setup({
  -- All keys are optional. These are the defaults on Neovim 0.11.2 and newer.
  mappings = true,                       -- master switch for all keymaps
  max_lines = 0,                         -- disable matchup for buffers with
                                         -- more than this many lines (0 = off)
  matchpref = {},                        -- e.g. { html = { nolists = true } }
  delim = {
    noskips = 0, nomids = false, stopline = 1500, count_fail = false, count_max = 8,
  },
  matchparen = {
    enable = true, stopline = 400, timeout = 300, insert_timeout = 60,
    singleton = false, pumvisible = true, nomode = '', hi_background = false,
    offscreen = { method = 'status', scrolloff = 0 }, -- false disables previews
    start_sign = '▶', end_sign = '◀',
    deferred = false, deferred_show_delay = 50, deferred_hide_delay = 700,
    deferred_fade_time = 0,
  },
  motion   = { enable = true, cursor_end = true, override_Npercent = 6, keepjumps = false },
  text_obj = { enable = true, linewise_operators = { 'd', 'y' } },
  treesitter = {
    enable = true,
    disabled = {}, stopline = 400, enable_quotes = true,
    include_match_words = false, disable_virtual_text = false,
    max_lines = 2000,                    -- use the classic engine instead for
                                         -- buffers over this many lines (0 = off)
  },
})
```

Timeouts and delays use milliseconds. Highlighting checks its own deadline during
searches. An expensive position can skip a highlight and retry on the next update.
Individual host calls and regex evaluations can run past the deadline. Some filetypes
have a tighter default, such as 100 ms for OCaml. Enable `matchparen.deferred` to wait
for a pause before highlighting. The `status` preview updates on scroll and resize
events and restores the previous window statusline when cleared.

- `max_lines` limits the whole plugin. Zero allows any buffer size.
- `treesitter.max_lines` limits only Tree-sitter. Larger buffers use classic matching.
  Zero allows parsing at any size. Tree-sitter defaults to enabled from Neovim 0.11.2.
- `treesitter.include_match_words` keeps short `match_words` rules with no ASCII
  letters when a tree is active. Ordinary `matchpairs` remain available.
  `treesitter.disabled` accepts filetypes and grammar names.

## Matching behavior

**Classic matching** uses `matchpairs`, native filetype definitions and buffer-local
`match_words` rules. Rust translates Vim patterns, scans for candidate positions and
checks the exact match, including word boundaries, syntax constraints and backreferences.
Simple punctuation pairs use byte scans. Reverse scans start near the cursor and retain
the whole line for anchors, overlapping matches and lookaround. The engine fetches
buffer text in 128-line blocks as needed, keyed by buffer and revision.

**Tree-sitter matching** loads installed parsers from `parser/` on the runtime path
and reads `queries/<language>/matchup.scm`, including the queries in `after/`.
It uses the Rust `tree-sitter` crate directly. Each buffer caches a tree and a small
number of query regions. After an edit, the engine checks the recorded changed range
against the previous revision and uses a full snapshot when it cannot establish the
range. Large enclosing scopes can expand beyond the initial query region. Missing
grammars and failed parses fall back to classic rules. A root parse exceeding the
250 ms cooperative budget disables further attempts for that buffer until reload
or unload.

Markdown supports first-level inline content and fenced code with an installed grammar
and matching queries. General nested language injections and custom Lua language
registrations are outside this implementation. Other limitations include incomplete
Vim regex dialect support, syntax-based coloring in statusline previews, and no
popup preview, surround or transmute commands.

**Trusted configuration** matters. Native filetype rules can extend or replace the
buffer's defaults. Later changes to the buffer variables take precedence while
their values differ from the original inputs. `buffer_config()` reports the effective rules.
Expression-valued `b:match_words`, raw `b:match_skip` and applicable custom operator
expressions can execute through Neovim. Only set them from trusted sources.

## Performance

`make bench-local` runs the [Rust benchmark driver](bench/hotpaths.rs) inside headless
Neovim. It tests each result, discards one warm-up and reports the median and p95 in
microseconds, including the editor calls. The following table compares release builds
of this project on a Linux x86-64 Xeon E5-2682 v4 with Neovim 0.14.0-dev (`fccbf6028b`).
Each entry is the median of three run medians. The warm operations reuse state in a
single editor process per run.

| Operation | `6fabddd` (µs) | Updated (µs) |
| --- | ---: | ---: |
| Match a short `(x)` pair | 16.1 | 7.6 |
| Match the last pair in 20,000 bracket bytes with keyword rules | 6,339 | 13.3 |
| Edit and match one line in 25,000 lines | 655 | 34.3 |
| Match the first and last lines across 25,000 lines | 70,333 | 663 |
| Find the enclosing pair after 501 sibling pairs | 4,740 | 31.4 |
| Find outer braces around 1,000 unclosed parentheses | 524,369 | 10.5 |
| Match a cached Lua function in 1,500 lines with Tree-sitter | 6,761 | 9.5 |
| Change a Lua return value and match the function | 7,435 | 451 |
| Refresh an offscreen preview with a long CJK line | 5,932 | 62.8 |

During 240 edits of the 25,000-line fixture, median process RSS growth dropped from
36,164 KiB to 0 KiB at the measurement resolution. RSS measures resident pages and
does not count individual allocations. The [classic comparison](bench/RESULTS.md)
uses a separate vim-matchup checkout and includes bounded searches that miss.

## Verification

Use `make test` for Rust unit tests. `make smoke` builds and installs the release
module, runs the [Rust integration suite](tests/headless/regression.rs) and checks
highlights, motions and previews with both engines. `make headless` runs just the
integration suite. These checks need the fixture grammars available on the runtime path.

For differential tests and reference benchmarks, set `ORIG` to a compatible
vim-matchup checkout (tested with `0106b1a`). `SITE` should contain the installed
`parser/` directory. The default is Neovim's data directory followed by `/site`.

```sh
export ORIG=/path/to/vim-matchup
export SITE="$HOME/.local/share/nvim/site"
make diff diff-ts
python3 bench/gen.py
make bench
make bench-ts
```

The diff harness compares current, next, previous, matching and enclosing results at
1,308 positions in Vim, Lua, C and HTML samples. It refreshes the reference's
Tree-sitter memo at each position to avoid stale delimiter IDs. All differences fail
the comparison. `make bench` writes `bench/RESULTS.md` and can take tens of minutes.
`make bench-ts` runs each file in a fresh process with `treesitter.max_lines = 0`
and verifies that both plugins used Tree-sitter.

## Source guide

- `src/engine.rs`, `lines.rs`, `vimregex.rs`, `words.rs` and `skip.rs` implement classic matching.
- `src/treesitter.rs` loads grammars, updates trees and resolves query captures.
- `src/motion.rs`, `textobj.rs` and `matchparen.rs` implement editing and rendering.
- `src/state.rs` and `ftplugin.rs` manage options, filetype rules and caches.
- `src/lua.rs`, `setup.rs` and `keymaps.rs` register native Rust callbacks using `mlua`.
  `src/nvimrs.rs` contains version-specific bindings alongside `nvim-oxi`.

## License

MIT. The queries in `after/queries/` come from vim-matchup (MIT, © Andy Massimino).
`src/ftplugin.rs` ports its `after/ftplugin/*.vim` delimiter definitions.
