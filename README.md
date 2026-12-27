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
0.13.0 and 0.14.0-dev (`2e57153ec4`). Some hot paths use version-specific C API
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

Operator motions that have no destination leave the buffer unchanged. This includes
a count that makes a full cycle and a block whose only other endpoint is a virtual
Tree-sitter close. A virtual close can still bound a text object.

In HTML, `i%` selects the contents of a paired element and `a%` includes both
complete tags, even with multiline attributes or quoted `>` characters. If
Tree-sitter supplies only a virtual close for a missing end tag, the selection
is cancelled. Set `matchpref = { html = { classic_textobj = true } }` to use
ordinary delimiter boundaries.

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
Simple punctuation pairs use byte scans. The engine builds scanners on demand and
skips rules when a required marker, such as a tag's `<`, is missing. Reverse scans
start near the cursor and retain the whole line for anchors, overlapping matches
and lookaround. The engine fetches buffer text in 128-line blocks as needed, keyed
by buffer and revision.

For custom rules, `\w` matches ASCII letters, digits and underscore. The plugin
reads the character options used by the rules and tracks changes to those options.

| Pattern | Characters |
| --- | --- |
| `\k` | Keywords according to `iskeyword`, `lisp` and Neovim's Unicode classes |
| `\i` | Identifiers according to `isident`, limited to Latin-1 |
| `\f` | Filename characters according to `isfname` and all code points above Latin-1 |
| `\p` | Printable characters, including `isprint` adjustments on Neovim 0.11 and 0.12 |

The uppercase forms of these four patterns exclude ASCII digits. Word boundaries
distinguish Unicode character classes, such as Latin and CJK text. The tables
match the tested Neovim versions, including the different treatment of superscripts
and subscripts in 0.11. Future Unicode tables can differ.

**Tree-sitter matching** loads installed parsers from `parser/` on the runtime path
and reads `queries/<language>/matchup.scm`, including the queries in `after/`.
It uses the Rust `tree-sitter` crate directly. Each buffer caches a tree and up to
eight query regions. Searches start near the cursor and compare nearby classic
brackets with Tree-sitter captures. A tie goes to Tree-sitter. After an edit,
the engine checks the changed range against the previous revision and uses a full
snapshot if it cannot establish the range. Large enclosing scopes can expand
beyond the initial query region. Missing grammars and failed parses fall back to
classic rules. A root parse exceeding the 250 ms cooperative budget disables
further attempts for that buffer until reload or unload.

**Enclosing searches** can reuse verified endpoints of completed sibling pairs
while the text and rules stay unchanged. The first search after an edit checks
the affected buffer again. Results that depend on syntax definitions or a custom
skip expression are evaluated again on each operation.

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
of this project on a Linux x86-64 Xeon E5-2682 v4 with Neovim 0.14.0-dev (`2e57153ec4`).
Each entry is the median of three run medians. Each run uses a fresh editor process.
To compare another installed build with the same driver, run
`MRS_ROOT=/path/to/other/checkout make bench-local` from this checkout.

| Operation | `6fabddd` (µs) | Updated (µs) |
| --- | ---: | ---: |
| Match a short `(x)` pair | 16.8 | 7.0 |
| Match the last pair in 20,000 bracket bytes with keyword rules | 6,281 | 8.4 |
| Check a non-delimiter at the end of a 10,504-byte Vim line | 18,737 | 19.8 |
| Search backward through 250 HTML lines with no tags | 30,485 | 85.8 |
| Match a Lua block containing 330 `if`/`else` blocks | 3,569 | 531 |
| Edit and match one line in 25,000 lines | 656 | 33.5 |
| Match the first and last lines across 25,000 lines | 70,437 | 722 |
| Find the enclosing pair after 501 sibling pairs | 4,926 | 32.9 |
| Find outer braces around 1,000 unclosed parentheses | 499,568 | 9.5 |
| Match different pairs among 2,500 Lua calls with Tree-sitter | 46,465 | 10.4 |
| Find a Python list around 500 calls with Tree-sitter | 643,826 | 87.5 |
| Repeat the Python search with syntax highlighting enabled | 695,909 | 17,095 |
| Move the closing bracket and repeat the search with syntax enabled | 698,175 | 18,707 |
| Match a cached Lua function in 1,500 lines with Tree-sitter | 6,870 | 4.4 |
| Change a Lua return value and match the function | 7,432 | 346 |
| Refresh an offscreen preview with a long CJK line | 5,769 | 63.8 |

The first two Python searches move the cursor within a list on an unchanged tree.
The edit case inserts or removes a line before the closing bracket and checks
its new row each time. Initial parsing and rule compilation are outside these
measurements.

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
and verifies that both plugins used Tree-sitter and found matching pairs.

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
