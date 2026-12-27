//! Pure-Rust treesitter matching engine.
//!
//! Port of vim-matchup's `lua/treesitter-matchup/internal.lua` with NO
//! dependency on the `vim.treesitter` Lua API: grammar parsers are loaded
//! from the runtimepath `parser/` directories via `libloading`, and the
//! `matchup.scm` queries (copied from vim-matchup, MIT) are compiled with
//! the `tree-sitter` crate, including `; inherits:` concatenation and the
//! `#eq?` / `#not-has-parent?` / `#lua-match?` predicates.
//!
//! Trees are cached per buffer by changedtick and re-parsed incrementally:
//! the previous and new snapshots are compared at UTF-8 boundaries to build a
//! `tree_sitter::InputEdit`.

use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::{ControlFlow, Range};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use libloading::Library;
use mlua::ObjectLike;
use nvim_oxi::api::Buffer;
use tree_sitter::{
    InputEdit, Language, Node, ParseOptions, ParseState, Parser, Point, Query, QueryCursor,
    StreamingIterator, Tree,
};
use tree_sitter_language::LanguageFn;

use crate::engine::{Ctx, Direction, GetDelimOpts};
use crate::lines::{Changes, Lines, Source};
use crate::state::{GOpts, State};
use crate::types::Delim;
use crate::words::Side;

/// Sentinel `Delim::set` value marking treesitter-engine delims.
pub const TS_SET: usize = usize::MAX - 1;

/// Wall-clock bound on a single parse before it is abandoned.
const PARSE_TIMEOUT: Duration = Duration::from_micros(250_000);

// ---------------------------------------------------------------------------
// Data types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MatchType {
    Scope,
    Open,
    Mid,
    Close,
    Skip,
}

/// Zero-based start and exclusive end positions, measured in bytes.
type Span = (i64, i64, i64, i64);

/// Identifiers such as the "if" in @open.if, @mid.if.1 and @scope.if
/// are query-local. Intern them once instead of allocating strings for
/// every match and every enclosing scope in every window.
#[derive(Clone, Copy)]
struct Capture {
    identifier: usize,
    mtype: MatchType,
    quote: bool,
}

struct CompiledQuery {
    query: Query,
    captures: Vec<Option<Capture>>,
    identifiers: usize,
}

impl CompiledQuery {
    fn new(query: Query) -> Self {
        let mut ids = HashMap::new();
        let captures = query
            .capture_names()
            .iter()
            .map(|name| {
                let (kind, suffix) = name.split_once('.')?;
                let mtype = match kind {
                    "scope" => MatchType::Scope,
                    "open" => MatchType::Open,
                    "mid" => MatchType::Mid,
                    "close" => MatchType::Close,
                    _ => return None,
                };
                let key = suffix.split('.').next()?;
                let next = ids.len();
                Some(Capture {
                    identifier: *ids.entry(key).or_insert(next),
                    mtype,
                    quote: matches!(mtype, MatchType::Open | MatchType::Close)
                        && key.contains("quote"),
                })
            })
            .collect();
        let identifiers = ids.len();
        Self {
            query,
            captures,
            identifiers,
        }
    }
}

struct TsMatch {
    identifier: usize,
    mtype: MatchType,
    range: Span,
    length: i64,
    /// Byte range of the last captured node, for scope parent-walks.
    last_node: (usize, usize),
    scope: OnceCell<Option<Span>>,
}

/// Keep the origin with the seed. A long outward search cannot evict it.
#[derive(Debug)]
pub struct CachedDelim {
    bufnr: i32,
    tick: u32,
    range: Span,
    key: usize,
    scope: Span,
}

pub(crate) struct BufTree {
    lang: String,
    /// Included rows in buffer coordinates. An embedded tree may cover
    /// only one paragraph of an otherwise large Markdown document.
    rows: Range<usize>,
    tree: Tree,
    source: Rc<Source>,
    windows: RefCell<Vec<Rc<MatchWindow>>>,
    markdown: OnceCell<Vec<Embedded>>,
}

/// A first-level Markdown region, parsed only when its rows are queried.
/// Included ranges keep every child node in the buffer's coordinate system.
struct Embedded {
    range: tree_sitter::Range,
    lang: String,
    tree: OnceCell<Option<BufTree>>,
}

#[derive(Clone)]
struct CachedTree {
    tick: u32,
    tree: Rc<BufTree>,
}

#[derive(Default)]
pub struct TsState {
    lang_failed: HashSet<String>,
    queries: HashMap<String, Rc<CompiledQuery>>,
    query_failed: HashSet<String>,
    trees: HashMap<i32, CachedTree>,
    /// Keep one on_lines listener across filetype switches and :MatchupReload.
    changes: HashMap<i32, Rc<Changes>>,
    /// (bufnr) -> (filetype, verdict); invalidated when the filetype changes
    verdicts: HashMap<i32, (String, Option<String>)>,
    /// Buffers whose last parse failed (in practice, exceeded the timeout
    /// budget). A failed parse yields no tree, so without this latch every
    /// operation would re-attempt it and re-pay the whole 250 ms - and
    /// `get_surrounding` alone calls `ensure_tree` once per step of its outward
    /// walk, all within a single operation. Sticky until `invalidate`
    /// (`MatchupReload` / `BufDelete`), mirroring `lang_failed` / `query_failed`.
    parse_failed: HashMap<i32, String>,
    // Fields drop in declaration order. Keep the libraries mapped until all
    // queries, trees, and finally the Language handles have been dropped.
    libs: HashMap<String, (Language, Library)>,
}

// ---------------------------------------------------------------------------
// Language / parser loading
// ---------------------------------------------------------------------------

// Let Neovim handle escaped commas and package directories. The host owns
// all returned strings until mlua has copied them into Rust.
fn runtime_files(state: &State, pattern: &str, all: bool) -> Vec<String> {
    let Some(rt) = state.runtime.get() else {
        return Vec::new();
    };
    rt.api
        .call_function("nvim_get_runtime_file", (pattern, all))
        .unwrap_or_default()
}

fn valid_language(lang: &str) -> bool {
    !lang.is_empty()
        && lang.len() <= 64
        && lang
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `lang` may contain dashes (markdown-inline); parser symbols use
/// underscores.
fn sym_lang(lang: &str) -> String {
    lang.replace('-', "_")
}

fn find_parser(state: &State, lang: &str) -> Option<PathBuf> {
    if !valid_language(lang) {
        return None;
    }
    let name = sym_lang(lang);
    for extension in ["so", std::env::consts::DLL_EXTENSION] {
        let pattern = format!("parser/{name}.{extension}");
        if let Some(path) = runtime_files(state, &pattern, false).first() {
            return Some(PathBuf::from(path));
        }
        if extension == std::env::consts::DLL_EXTENSION {
            break;
        }
    }
    None
}

/// Load (and cache) the treesitter Language for `lang` by dlopen'ing the
/// runtimepath parser and resolving its `tree_sitter_<lang>` symbol.
pub fn language(state: &State, lang: &str) -> Option<Language> {
    {
        let ts = state.ts.borrow();
        if let Some((l, _)) = ts.libs.get(lang) {
            return Some(l.clone());
        }
        if ts.lang_failed.contains(lang) {
            return None;
        }
    }
    let loaded = (|| -> Option<Language> {
        let path = find_parser(state, lang)?;
        // SAFETY: `path` is a real treesitter parser `.so` found on the
        // runtimepath. `Library::new` dlopens it and `lib.get` resolves the
        // `tree_sitter_<lang>` symbol, which by the treesitter ABI is an
        // `extern "C" fn() -> *const TSLanguage` - matching the annotated type,
        // so `*func` is a valid function pointer and `LanguageFn::from_raw`
        // wraps a genuine language fn. The `Library` is stored in `ts.libs`
        // beside the returned `Language`, keeping the dylib (and the code/data
        // its fn pointer references) loaded for as long as the Language lives.
        // Residual risk is a malformed/incompatible parser `.so` on the rtp
        // exporting a wrong-signature symbol - the same trust nvim itself places
        // in runtimepath parsers.
        unsafe {
            let lib = Library::new(&path).ok()?;
            let sym = format!("tree_sitter_{}\0", sym_lang(lang));
            let func: libloading::Symbol<unsafe extern "C" fn() -> *const ()> =
                lib.get(sym.as_bytes()).ok()?;
            let language = Language::new(LanguageFn::from_raw(*func));
            // keep the library alive alongside the language
            let mut ts = state.ts.borrow_mut();
            ts.libs.insert(lang.to_string(), (language.clone(), lib));
            Some(language)
        }
    })();
    if loaded.is_none() {
        state.ts.borrow_mut().lang_failed.insert(lang.to_string());
    }
    loaded
}

// ---------------------------------------------------------------------------
// Query loading (`; inherits:` aware)
// ---------------------------------------------------------------------------

fn runtime_query_files(state: &State, lang: &str) -> Vec<PathBuf> {
    if !valid_language(lang) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for pat in [
        format!("queries/{lang}/matchup.scm"),
        format!("after/queries/{lang}/matchup.scm"),
    ] {
        for path in runtime_files(state, &pat, true) {
            // The runtimepath often contains both the plugin root
            // and its after/ directory. Compile each file once.
            let path = PathBuf::from(path);
            if !out.contains(&path) {
                out.push(path);
            }
        }
    }
    out
}

fn parse_inherits(text: &str) -> Vec<String> {
    let mut langs = Vec::new();
    for line in text.lines() {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix(';') {
            let rest = rest.trim();
            if let Some(list) = rest
                .strip_prefix("inherits:")
                .or_else(|| rest.strip_prefix("inherits :"))
            {
                for l in list.split(',') {
                    let l = l.trim();
                    if !l.is_empty() {
                        langs.push(l.to_string());
                    }
                }
            }
            continue;
        }
        // only leading comment lines carry the directive
        break;
    }
    langs
}

fn query_source(state: &State, lang: &str, seen: &mut HashSet<String>, out: &mut String) {
    if !seen.insert(lang.to_string()) {
        return;
    }
    // parents first (nvim prepends inherited queries)
    let files = runtime_query_files(state, lang);
    let texts: Vec<String> = files
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    for t in &texts {
        for parent in parse_inherits(t) {
            query_source(state, &parent, seen, out);
        }
    }
    for t in &texts {
        out.push_str(t);
        out.push('\n');
    }
}

/// Compile (and cache) the matchup query for `lang`, resolving `; inherits:`.
fn query(state: &State, lang: &str) -> Option<Rc<CompiledQuery>> {
    {
        let ts = state.ts.borrow();
        if let Some(q) = ts.queries.get(lang) {
            return Some(Rc::clone(q));
        }
        if ts.query_failed.contains(lang) {
            return None;
        }
    }
    // A fence label can come from buffer text. Require a valid parser
    // name and an installed matchup query before looking up any library.
    if !valid_language(lang) {
        return None;
    }
    let mut src = String::new();
    let mut seen = HashSet::new();
    query_source(state, lang, &mut seen, &mut src);
    if src.trim().is_empty() {
        state.ts.borrow_mut().query_failed.insert(lang.to_string());
        return None;
    }
    let language = language(state, lang)?;
    match Query::new(&language, &src) {
        Ok(q) => {
            let q = Rc::new(CompiledQuery::new(q));
            state
                .ts
                .borrow_mut()
                .queries
                .insert(lang.to_string(), Rc::clone(&q));
            Some(q)
        }
        Err(e) => {
            crate::matchparen::trace_with(|| format!("TS query compile failed for {lang}: {e}"));
            state.ts.borrow_mut().query_failed.insert(lang.to_string());
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Tree cache with incremental parsing
// ---------------------------------------------------------------------------

/// A single edit covering the changed bytes. Use the source offsets from
/// the snapshot instead of counting newlines three times on each keystroke.
fn diff_edit(old: &Source, new: &Source) -> Option<InputEdit> {
    if std::ptr::eq(old, new) {
        return None;
    }
    let ob = old.text.as_bytes();
    let nb = new.text.as_bytes();
    let mut start = 0usize;
    while start < ob.len() && start < nb.len() && ob[start] == nb[start] {
        start += 1;
    }
    if start == ob.len() && start == nb.len() {
        return None;
    }
    let mut eold = ob.len();
    let mut enew = nb.len();
    while eold > start && enew > start && ob[eold - 1] == nb[enew - 1] {
        eold -= 1;
        enew -= 1;
    }
    // A common prefix or suffix can end partway through a code point.
    // Extend the edit outwards so both sides remain valid UTF-8.
    let start = old.text.floor_char_boundary(start);
    let eold = old.text.ceil_char_boundary(eold);
    let enew = new.text.ceil_char_boundary(enew);
    Some(InputEdit {
        start_byte: start,
        old_end_byte: eold,
        new_end_byte: enew,
        start_position: point_at(old, start),
        old_end_position: point_at(old, eold),
        new_end_position: point_at(new, enew),
    })
}

fn point_at(source: &Source, byte: usize) -> Point {
    let row = source.line_starts.partition_point(|&start| start <= byte) - 1;
    Point::new(row, byte - source.line_starts[row])
}

fn parse_tree(
    lang: &Language,
    source: &Source,
    previous: Option<&Tree>,
    included: &[tree_sitter::Range],
) -> Option<Tree> {
    let started = Instant::now();
    let mut parser = Parser::new();
    parser.set_language(lang).ok()?;
    parser.set_included_ranges(included).ok()?;
    let mut progress = |_: &ParseState| {
        if started.elapsed() >= PARSE_TIMEOUT {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let bytes = source.text.as_bytes();
    parser.parse_with_options(
        &mut |i, _| bytes.get(i..).unwrap_or_default(),
        previous,
        Some(ParseOptions::new().progress_callback(&mut progress)),
    )
}

/// Share the parsed tree, source and row offsets on every warm operation.
/// A filetype switch can change the grammar without changing changedtick.
pub(crate) fn ensure_tree(state: &State, lines: &Lines, lang: &str) -> Option<Rc<BufTree>> {
    let bufnr = lines.bufnr();
    let old = {
        let ts = state.ts.borrow();
        if ts.parse_failed.get(&bufnr).is_some_and(|s| s == lang) {
            return None;
        }
        ts.trees
            .get(&bufnr)
            .filter(|cached| cached.tree.lang == lang)
            .cloned()
    };
    if let Some(cached) = old.as_ref().filter(|cached| cached.tick == lines.tick) {
        lines.share_source(&cached.tree.source);
        return Some(Rc::clone(&cached.tree));
    }

    let changes = state.ts.borrow().changes.get(&bufnr).cloned();
    let source = old
        .as_ref()
        .and_then(|c| changes.as_ref()?.update(lines, c.tick, &c.tree.source))
        .or_else(|| lines.source())?;
    let language = language(state, lang)?;
    let old_tree = if let Some(cached) = old {
        let bt = cached.tree;
        let Some(edit) = diff_edit(&bt.source, &source) else {
            // Replacing a line with itself or undoing before the next read
            // can advance changedtick without changing the source. Reuse
            // the parse and cached query windows, including embedded regions.
            lines.share_source(&bt.source);
            state.ts.borrow_mut().trees.insert(
                bufnr,
                CachedTree {
                    tick: lines.tick,
                    tree: Rc::clone(&bt),
                },
            );
            return Some(bt);
        };
        let mut tree = bt.tree.clone();
        tree.edit(&edit);
        Some(tree)
    } else {
        None
    };
    lines.share_source(&source);

    // bound worst-case parse time; a timed-out parse yields None and the
    // engine falls back to classic matching
    let parsed = parse_tree(&language, &source, old_tree.as_ref(), &[]);
    let tree = match parsed {
        Some(t) => t,
        None => {
            state
                .ts
                .borrow_mut()
                .parse_failed
                .insert(bufnr, lang.to_owned());
            return None;
        }
    };
    // Reading tiny buffers outright is cheaper than attaching a listener.
    if changes.is_none() && lines.total > crate::lines::BLOCK_LINES {
        if let Some(changes) = Changes::attach(state, bufnr) {
            state.ts.borrow_mut().changes.insert(bufnr, changes);
        }
    }
    let mut ts = state.ts.borrow_mut();
    ts.parse_failed.remove(&bufnr);
    let bt = Rc::new(BufTree {
        lang: lang.to_owned(),
        rows: 0..lines.total,
        tree,
        source,
        windows: RefCell::default(),
        markdown: OnceCell::new(),
    });
    ts.trees.insert(
        bufnr,
        CachedTree {
            tick: lines.tick,
            tree: Rc::clone(&bt),
        },
    );
    Some(bt)
}

// ---------------------------------------------------------------------------
// Match collection (port of get_lang_matches)
// ---------------------------------------------------------------------------

/// Byte offset of a (row, 0-based byte col) point, clamped to the text.
fn byte_at(line_starts: &[usize], text_len: usize, row: i64, col: i64) -> usize {
    if row < 0 {
        return 0;
    }
    let r = (row as usize).min(line_starts.len().saturating_sub(1));
    let start = line_starts[r];
    let end = if r + 1 < line_starts.len() {
        line_starts[r + 1].saturating_sub(1).max(start)
    } else {
        text_len
    };
    if col < 0 {
        return start;
    }
    (start + col as usize).min(end)
}

fn line_text(
    text: &str,
    line_starts: &[usize],
    row: usize,
    sc: i64,
    ec_row_same: bool,
    ec: i64,
) -> String {
    if row + 1 >= line_starts.len() {
        return String::new();
    }
    let s = line_starts[row];
    let e = line_starts[row + 1].saturating_sub(1).max(s); // strip \n
    let from = if sc < 0 { 0 } else { (s + sc as usize).min(e) };
    let to = if ec_row_same {
        if ec < 0 {
            e
        } else {
            (s + ec as usize).min(e).max(from)
        }
    } else {
        e
    };
    text.get(from..to).unwrap_or_default().to_string()
}

/// Minimal Lua-pattern matcher for `#lua-match?` (only the constructs used
/// by the shipped queries: literal text, `^` anchor, `%x` classes).
fn lua_match(text: &str, pat: &str) -> bool {
    let pb: Vec<char> = pat.chars().collect();
    let anchored = pb.first() == Some(&'^');
    let p = if anchored { &pb[1..] } else { &pb[..] };
    let tb: Vec<char> = text.chars().collect();
    let starts = if anchored { 0..=0 } else { 0..=tb.len() };
    for start in starts {
        if match_at(&tb, start, p) {
            return true;
        }
    }
    false
}

fn match_at(tb: &[char], mut ti: usize, p: &[char]) -> bool {
    let mut pi = 0;
    while pi < p.len() {
        match p[pi] {
            '$' if pi + 1 == p.len() => return ti == tb.len(),
            '%' if pi + 1 < p.len() => {
                let cls = p[pi + 1];
                let c = match tb.get(ti) {
                    Some(c) => *c,
                    None => return false,
                };
                let ok = match cls {
                    'a' => c.is_alphabetic(),
                    'd' => c.is_ascii_digit(),
                    's' => c.is_whitespace(),
                    'w' => c.is_alphanumeric(),
                    'A' => !c.is_alphabetic(),
                    'D' => !c.is_ascii_digit(),
                    'S' => !c.is_whitespace(),
                    'W' => !c.is_alphanumeric(),
                    other => c == other,
                };
                if !ok {
                    return false;
                }
                ti += 1;
                pi += 2;
            }
            '.' => {
                if ti >= tb.len() {
                    return false;
                }
                ti += 1;
                pi += 1;
            }
            c => {
                if tb.get(ti) != Some(&c) {
                    return false;
                }
                ti += 1;
                pi += 1;
            }
        }
    }
    true
}

fn eval_general_predicates(
    q: &Query,
    pattern_index: usize,
    captures: &[tree_sitter::QueryCapture],
    text: &[u8],
) -> bool {
    for pred in q.general_predicates(pattern_index) {
        let op = pred.operator.as_ref();
        match op {
            "not-has-parent?" => {
                if let Some(tree_sitter::QueryPredicateArg::Capture(idx)) = pred.args.first() {
                    let node = captures.iter().find(|c| c.index == *idx).map(|c| c.node);
                    let kind = match pred.args.get(1) {
                        Some(tree_sitter::QueryPredicateArg::String(s)) => s.as_ref(),
                        _ => continue,
                    };
                    if let Some(n) = node {
                        if let Some(p) = n.parent() {
                            if p.kind() == kind {
                                return false;
                            }
                        }
                    }
                }
            }
            "lua-match?" => {
                if let Some(tree_sitter::QueryPredicateArg::Capture(idx)) = pred.args.first() {
                    let node = captures.iter().find(|c| c.index == *idx).map(|c| c.node);
                    let pat = match pred.args.get(1) {
                        Some(tree_sitter::QueryPredicateArg::String(s)) => s.as_ref(),
                        _ => continue,
                    };
                    if let Some(n) = node {
                        let t = n.utf8_text(text).unwrap_or("");
                        if !lua_match(t, pat) {
                            return false;
                        }
                    }
                }
            }
            // unknown predicates: mirror nvim's leniency for query files we
            // did not write; they neither add nor remove structure here
            _ => {}
        }
    }
    true
}

/// Query results belong to a single immutable tree. Resolve parents only for
/// the few candidates that survive direction and position filtering.
struct MatchWindow {
    rows: Range<usize>,
    quotes: bool,
    delims: Vec<TsMatch>,
    scopes: Vec<HashSet<Span>>,
}

impl MatchWindow {
    fn containing_scope(&self, tree: &Tree, m: &TsMatch) -> Option<Span> {
        *m.scope.get_or_init(|| {
            let set = &self.scopes[m.identifier];
            if set.is_empty() {
                return None;
            }
            let (start, end) = m.last_node;
            let mut node = tree.root_node().descendant_for_byte_range(start, end)?;
            loop {
                let sp = node.start_position();
                let ep = node.end_position();
                let range = (
                    sp.row as i64,
                    sp.column as i64,
                    ep.row as i64,
                    ep.column as i64,
                );
                if set.contains(&range) {
                    return Some(range);
                }
                node = node.parent()?;
            }
        })
    }
}

fn markdown_regions(tree: &Tree, source: &Source) -> Vec<Embedded> {
    let mut regions = Vec::new();
    let mut pending = vec![tree.root_node()];
    let mut cursor = tree.walk();
    while let Some(node) = pending.pop() {
        let lang = match node.kind() {
            "inline" | "pipe_table_cell" => "markdown_inline",
            "code_fence_content" => {
                let Some(label) = node
                    .parent()
                    .and_then(|n| n.child_by_field_name("info_string"))
                    .and_then(|n| n.named_child(0))
                    .and_then(|n| n.utf8_text(source.text.as_bytes()).ok())
                else {
                    continue;
                };
                match label {
                    "js" => "javascript",
                    "ts" => "typescript",
                    "py" => "python",
                    "rs" => "rust",
                    "sh" => "bash",
                    _ => label,
                }
            }
            _ => {
                pending.extend(node.named_children(&mut cursor));
                continue;
            }
        };
        if !node.byte_range().is_empty() && !lang.is_empty() && lang.len() <= 64 {
            regions.push(Embedded {
                range: node.range(),
                lang: lang.to_owned(),
                tree: OnceCell::new(),
            });
        }
    }
    regions.reverse();
    regions
}

impl BufTree {
    fn text(&self, m: &TsMatch) -> String {
        let (sr, sc, er, ec) = m.range;
        if sr < 0 {
            return String::new();
        }
        line_text(
            &self.source.text,
            &self.source.line_starts,
            sr as usize,
            sc,
            sr == er,
            ec,
        )
    }

    /// Query the grammar under the cursor. Parsing a single region keeps
    /// inline delimiters and identically named scopes in other fences apart.
    /// A fence delimiter itself belongs to the parent (end is exclusive).
    fn at(&self, ctx: &Ctx, pos: Point) -> &Self {
        if self.lang != "markdown" {
            return self;
        }
        let regions = self
            .markdown
            .get_or_init(|| markdown_regions(&self.tree, &self.source));
        let index = regions.partition_point(|r| r.range.end_point <= pos);
        let Some(region) = regions.get(index) else {
            return self;
        };
        if pos < region.range.start_point || ctx.gopts.ts_disabled.contains(&region.lang) {
            return self;
        }
        region
            .tree
            .get_or_init(|| {
                query(ctx.state, &region.lang)?;
                let grammar = language(ctx.state, &region.lang)?;
                let tree = parse_tree(&grammar, &self.source, None, &[region.range])?;
                let end = region.range.end_point;
                Some(BufTree {
                    lang: region.lang.clone(),
                    rows: region.range.start_point.row..end.row + usize::from(end.column != 0),
                    tree,
                    source: Rc::clone(&self.source),
                    windows: RefCell::default(),
                    markdown: OnceCell::new(),
                })
            })
            .as_ref()
            .unwrap_or(self)
    }

    /// Current lookups only need nodes intersecting the cursor row. A sibling
    /// search only needs the containing scope. Round these requests out to a
    /// small block to amortize cursor movement, within the configured limit.
    /// Directional lookups visit consecutive blocks in distance order.
    fn window(
        &self,
        ctx: &Ctx,
        row: usize,
        required: Option<Range<usize>>,
    ) -> Option<Rc<MatchWindow>> {
        let rows = query_rows(row, ctx.gopts.ts_stopline, ctx.lines.total, required)?;
        let quotes = ctx.gopts.ts_enable_quotes;
        {
            let mut windows = self.windows.borrow_mut();
            if let Some(i) = windows
                .iter()
                .position(|w| w.rows == rows && w.quotes == quotes)
            {
                windows[..=i].rotate_right(1);
                return Some(Rc::clone(&windows[0]));
            }
        }
        let q = query(ctx.state, &self.lang)?;
        let window = Rc::new(collect_matches(self, &q, rows, quotes, ctx)?);
        // Two active positions can each need a cursor block and a wider
        // scope. Keep them in recency order without growing on every move.
        const MAX_WINDOWS: usize = 4;
        let mut windows = self.windows.borrow_mut();
        windows.truncate(MAX_WINDOWS - 1);
        windows.insert(0, Rc::clone(&window));
        Some(window)
    }
}

fn query_rows(
    row: usize,
    stopline: usize,
    total: usize,
    required: Option<Range<usize>>,
) -> Option<Range<usize>> {
    if row >= total {
        return None;
    }
    const BLOCK: usize = 64;
    let limit =
        row.saturating_sub(stopline)..row.saturating_add(stopline).saturating_add(1).min(total);
    let Some(required) = required else {
        return Some(limit);
    };
    let start = (required.start / BLOCK * BLOCK).max(limit.start);
    let end = (required.end.div_ceil(BLOCK) * BLOCK).min(limit.end);
    (start < end).then_some(start..end)
}

fn collect_matches(
    bt: &BufTree,
    compiled: &CompiledQuery,
    rows: Range<usize>,
    quotes: bool,
    ctx: &Ctx,
) -> Option<MatchWindow> {
    let q = &compiled.query;
    let mut cursor = QueryCursor::new();
    cursor.set_point_range(Point::new(rows.start, 0)..Point::new(rows.end, 0));
    let bytes = bt.source.text.as_bytes();
    let mut check = |_: &tree_sitter::QueryCursorState| {
        if ctx.cancelled() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let mut matches = cursor.matches_with_options(
        q,
        bt.tree.root_node(),
        bytes,
        tree_sitter::QueryCursorOptions::new().progress_callback(&mut check),
    );
    let mut out = MatchWindow {
        rows,
        quotes,
        delims: Vec::new(),
        scopes: vec![HashSet::new(); compiled.identifiers],
    };
    let mut seen = HashSet::new();
    // A repeated capture uses the start of its first node and end of its
    // last. Reuse these slots and preserve first occurrence order.
    let mut groups: Vec<Option<(Node, Node)>> = vec![None; q.capture_names().len()];
    let mut order = Vec::new();
    while let Some(m) = matches.next() {
        // QueryMatches already applies Tree-sitter's built-in text predicates.
        if !eval_general_predicates(q, m.pattern_index, m.captures(), bytes) {
            continue;
        }
        for c in m.captures() {
            let Some(capture) = compiled.captures[c.index as usize] else {
                continue;
            };
            if !quotes && capture.quote {
                continue;
            }
            let slot = &mut groups[c.index as usize];
            if let Some((_, last)) = slot {
                *last = c.node;
            } else {
                order.push((c.index, capture));
                *slot = Some((c.node, c.node));
            }
        }
        for (idx, capture) in order.drain(..) {
            let (first, last) = groups[idx as usize].take()?;
            let Capture {
                identifier, mtype, ..
            } = capture;
            let sp = first.start_position();
            let ep = last.end_position();
            let (sr, sc) = (sp.row as i64, sp.column as i64);
            let (mut er, mut ec) = (ep.row as i64, ep.column as i64);
            // internal.lua takes the raw start from first:range(), applying
            // #offset! only to the end obtained from ts.get_range(last).
            for pred in q.general_predicates(m.pattern_index) {
                use tree_sitter::QueryPredicateArg::{Capture, String};
                if pred.operator.as_ref() == "offset!" {
                    if let [Capture(i), _, _, String(dr), String(dc), ..] = pred.args.as_ref() {
                        if *i == idx {
                            er += dr.parse::<i32>().unwrap_or(0) as i64;
                            ec += dc.parse::<i32>().unwrap_or(0) as i64;
                        }
                    }
                }
            }
            // Keep the original half-open range even when the node ends
            // at column zero on the next row. Scope lookups compare this
            // against actual parent node positions.
            let range = (sr, sc, er, ec);
            if mtype == MatchType::Scope {
                out.scopes[identifier].insert(range);
                continue;
            }
            if !seen.insert(range) {
                continue;
            }
            let length = byte_at(&bt.source.line_starts, bytes.len(), er, ec) as i64
                - first.start_byte() as i64;
            out.delims.push(TsMatch {
                identifier,
                mtype,
                range,
                length,
                last_node: (last.start_byte(), last.end_byte()),
                scope: OnceCell::new(),
            });
        }
    }
    // Never publish a partial or cancelled query as a complete cache entry.
    drop(matches);
    (!ctx.cancelled() && !cursor.did_exceed_match_limit()).then_some(out)
}

// ---------------------------------------------------------------------------
// Engine entry points
// ---------------------------------------------------------------------------

/// Port of M.is_enabled + language resolution. `lang` = filetype for now
/// (nvim's get_lang only diverges for explicit registrations).
pub(crate) fn active_lang(
    state: &State,
    gopts: &GOpts,
    buf: &Buffer,
    total: usize,
) -> Option<String> {
    if !gopts.ts_enabled {
        return None;
    }
    // Oversized-buffer guard: parsing a big file can exceed the parser's
    // timeout budget, and the classic engine is much cheaper there.
    if gopts.ts_max_lines > 0 && total > gopts.ts_max_lines {
        return None;
    }
    let bufnr = buf.handle();
    let ft: String = crate::nvimrs::option_string("filetype", bufnr, 0)?;
    // Composite filetypes such as html.glimmer use the main grammar.
    let lang = ft.split('.').next()?;
    if lang.is_empty() || gopts.ts_disabled.iter().any(|s| s == &ft || s == lang) {
        return None;
    }
    {
        let ts = state.ts.borrow();
        if ts.parse_failed.get(&bufnr).is_some_and(|s| s == lang) {
            return None;
        }
        if let Some((cached_ft, verdict)) = ts.verdicts.get(&bufnr) {
            if *cached_ft == ft {
                return verdict.clone();
            }
        }
    }
    let verdict = query(state, lang).map(|_| lang.to_owned());
    state
        .ts
        .borrow_mut()
        .verdicts
        .insert(bufnr, (ft, verdict.clone()));
    verdict
}

fn is_in_range(m: &TsMatch, line: i64, col: i64) -> bool {
    let (rs, cs, re, ce) = m.range;
    let (ps, pe_row, pe_col) = (line, line, col + 1);
    if ps < rs {
        return false;
    }
    if ps == rs && col < cs {
        return false;
    }
    if pe_row > re {
        return false;
    }
    if pe_row == re && pe_col > ce {
        return false;
    }
    true
}

fn sides_for(side: &crate::words::SideQuery) -> &'static [MatchType] {
    use crate::words::SideQuery::*;
    match side {
        Open => &[MatchType::Open],
        Mid => &[MatchType::Mid],
        Close => &[MatchType::Close],
        Both => &[MatchType::Close, MatchType::Open],
        BothAll => &[MatchType::Close, MatchType::Mid, MatchType::Open],
        OpenMid => &[MatchType::Mid, MatchType::Open],
    }
}

fn side_of(mt: MatchType) -> Side {
    match mt {
        MatchType::Open => Side::Open,
        MatchType::Mid => Side::Mid,
        _ => Side::Close,
    }
}

/// Locate a seed without moving the window cursor.
pub(crate) fn get_delim(ctx: &Ctx, opts: &GetDelimOpts) -> Option<Delim> {
    let cur = opts.at.or_else(|| ctx.cursor())?;
    let row = cur.lnum.checked_sub(1)?;
    let col = opts.cursor_byte(ctx, cur)?;
    let distance = if opts.stopline == 0 {
        ctx.gopts.ts_stopline
    } else {
        ctx.gopts.ts_stopline.min(opts.stopline)
    };
    let rows = query_rows(row, distance, ctx.lines.total, None)?;
    let root = ctx.tree()?;
    let point = Point::new(row, col);
    let tree = root.at(ctx, point);
    let result = find_delim(tree, ctx, opts, point, &rows);
    if result.is_some() || opts.direction == Direction::Current || std::ptr::eq(root, tree) {
        return result;
    }

    // Next/prev can cross paragraphs (or fences of the same language).
    // Visit adjacent regions in distance order only on a miss, staying
    // inside the original search window. Never reparse the whole document.
    let forward = opts.direction == Direction::Next;
    let regions = root.markdown.get()?;
    let first = regions.partition_point(|r| {
        if forward {
            r.range.start_point <= point
        } else {
            r.range.end_point <= Point::new(rows.start, 0)
        }
    });
    let last = regions.partition_point(|r| {
        if forward {
            r.range.start_point.row < rows.end
        } else {
            r.range.end_point <= point
        }
    });
    let mut regions = regions
        .get(first..last)?
        .iter()
        .filter(|r| r.lang == tree.lang);
    let start = Instant::now();
    while let Some(region) = if forward {
        regions.next()
    } else {
        regions.next_back()
    } {
        if ctx.cancelled() || start.elapsed() >= PARSE_TIMEOUT {
            return None;
        }
        let other = root.at(ctx, region.range.start_point);
        if other.lang == tree.lang {
            if let Some(d) = find_delim(other, ctx, opts, point, &rows) {
                return Some(d);
            }
        }
    }
    None
}

fn find_delim(
    tree: &BufTree,
    ctx: &Ctx,
    opts: &GetDelimOpts,
    point: Point,
    rows: &Range<usize>,
) -> Option<Delim> {
    let Point { row, column: col } = point;
    let limit = tree.rows.start.max(rows.start)..tree.rows.end.min(rows.end);
    let mut probe = match opts.direction {
        Direction::Current => row,
        Direction::Next => row.max(limit.start),
        Direction::Prev => row.min(limit.end.checked_sub(1)?),
    };
    while limit.contains(&probe) && !ctx.cancelled() {
        // Each block covers every capture starting there. Once a candidate
        // wins, no farther block can contain a closer starting position.
        let window = tree.window(ctx, row, Some(probe..probe + 1))?;
        if let Some(info) = best_in_window(&window, ctx, opts, (row as i64, col as i64), &limit) {
            return make_delim(tree, ctx, opts, &window, info);
        }
        probe = match opts.direction {
            Direction::Current => break,
            Direction::Next => window.rows.end,
            Direction::Prev => window.rows.start.checked_sub(1)?,
        };
    }
    None
}

fn best_in_window<'a>(
    window: &'a MatchWindow,
    ctx: &Ctx,
    opts: &GetDelimOpts,
    pos: (i64, i64),
    limit: &Range<usize>,
) -> Option<&'a TsMatch> {
    let mut best: Option<&TsMatch> = None;
    for &side in sides_for(&opts.side) {
        if opts.direction == Direction::Current && side == MatchType::Mid && ctx.gopts.delim_nomids
        {
            continue;
        }
        for m in window.delims.iter().filter(|m| m.mtype == side) {
            let start = (m.range.0, m.range.1);
            // A parent match may also return captures in another block.
            // Only a current lookup can use a range starting before it.
            if opts.direction != Direction::Current
                && (!window.rows.contains(&(start.0 as usize))
                    || !limit.contains(&(start.0 as usize)))
            {
                continue;
            }
            let better = match opts.direction {
                Direction::Current => {
                    is_in_range(m, pos.0, pos.1) && best.is_none_or(|b| m.length < b.length)
                }
                Direction::Next => {
                    start >= pos && best.is_none_or(|b| start < (b.range.0, b.range.1))
                }
                Direction::Prev => {
                    start <= pos && best.is_none_or(|b| start > (b.range.0, b.range.1))
                }
            };
            if better {
                best = Some(m);
            }
        }
    }
    best
}

fn make_delim(
    tree: &BufTree,
    ctx: &Ctx,
    opts: &GetDelimOpts,
    window: &MatchWindow,
    info: &TsMatch,
) -> Option<Delim> {
    let scope = window.containing_scope(&tree.tree, info)?;
    let cached = CachedDelim {
        bufnr: ctx.buf.handle(),
        tick: ctx.lines.tick,
        range: info.range,
        key: info.identifier,
        scope,
    };
    Some(Delim {
        lnum: (info.range.0 + 1).max(0) as usize,
        cnum: (info.range.1 + 1).max(0) as usize,
        match_: tree.text(info),
        side: side_of(info.mtype),
        set: TS_SET,
        word_id: 0,
        skip: false,
        groups: HashMap::new(),
        augment_str: String::new(),
        augment_unresolved: Default::default(),
        highlighting: opts.highlighting,
        match_index: 0,
        ts: Some(Rc::new(cached)),
    })
}

/// Collect sibling delimiters in the seed's own scope.
pub(crate) fn get_matching(
    ctx: &Ctx,
    cached: &CachedDelim,
    down: bool,
) -> Vec<(String, usize, usize)> {
    if cached.bufnr != ctx.buf.handle() || cached.tick != ctx.lines.tick {
        return Vec::new();
    }
    let Some(tree) = ctx.tree() else {
        return Vec::new();
    };
    let (start, _, end, end_col) = cached.scope;
    let row = cached.range.0.max(0) as usize;
    let tree = tree.at(ctx, Point::new(row, cached.range.1.max(0) as usize));
    let required = start as usize..end as usize + 1;
    let Some(window) = tree.window(ctx, row, Some(required)) else {
        return Vec::new();
    };
    let counterpart = if down {
        MatchType::Close
    } else {
        MatchType::Open
    };
    let mut out = Vec::new();
    let mut got_close = false;
    for m in &window.delims {
        if m.mtype != counterpart && (ctx.gopts.delim_nomids || m.mtype != MatchType::Mid) {
            continue;
        }
        let (row, col, _, _) = m.range;
        if row < start || row > end || m.identifier != cached.key {
            continue;
        }
        let seed = (cached.range.0, cached.range.1);
        if (down && (row, col) <= seed) || (!down && (row, col) >= seed) {
            continue;
        }
        if ctx.cancelled() {
            return Vec::new();
        }
        if window.containing_scope(&tree.tree, m) != Some(cached.scope) {
            continue;
        }
        out.push((tree.text(m), (row + 1) as usize, (col + 1).max(0) as usize));
        got_close |= m.mtype == MatchType::Close;
    }
    out.sort_by_key(|m| (m.1, m.2));
    if down && !got_close {
        // Empty-match sentinel at the scope end.
        out.push((String::new(), end as usize + 1, end_col as usize + 1));
    }
    out
}

/// Drop cached trees for a buffer (called on MatchupReload / BufDelete).
pub fn invalidate(state: &State, bufnr: Option<i32>) {
    let mut ts = state.ts.borrow_mut();
    match bufnr {
        Some(b) => {
            ts.changes.remove(&b);
            ts.trees.remove(&b);
            ts.verdicts.remove(&b);
            ts.parse_failed.remove(&b);
        }
        None => {
            ts.trees.clear();
            ts.verdicts.clear();
            ts.parse_failed.clear();
            ts.lang_failed.clear();
            ts.queries.clear();
            ts.query_failed.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{diff_edit, query_rows, InputEdit, Point, Source};

    fn edit(old: &str, new: &str) -> Option<InputEdit> {
        let source = |text: &str| Source {
            text: text.to_owned(),
            line_starts: std::iter::once(0)
                .chain(text.match_indices('\n').map(|(i, _)| i + 1))
                .collect(),
        };
        diff_edit(&source(old), &source(new))
    }

    #[test]
    fn edit_positions_use_byte_columns_and_the_eof_sentinel() {
        let e = edit("a\n界x\nz\n", "a\n界\nzz\nz\n").unwrap();
        assert_eq!(e.start_position, Point::new(1, 3));
        assert_eq!(e.old_end_position, Point::new(1, 4));
        assert_eq!(e.new_end_position, Point::new(2, 2));
        let e = edit("a\n", "a\nb\n").unwrap();
        assert_eq!(e.start_position, Point::new(1, 0));
        assert_eq!(e.new_end_position, Point::new(2, 0));
        let e = edit("a\nb\n", "a\n").unwrap();
        assert_eq!(e.old_end_position, Point::new(2, 0));
        assert_eq!(e.new_end_position, Point::new(1, 0));
    }

    #[test]
    fn query_windows_cover_requested_rows_within_bounds() {
        assert_eq!(query_rows(63, 400, 160, Some(63..64)), Some(0..64));
        assert_eq!(query_rows(64, 400, 160, Some(63..129)), Some(0..160));
        assert_eq!(query_rows(64, 4, 160, Some(63..129)), Some(60..69));
        assert_eq!(query_rows(1, 4, 160, None), Some(0..6));
        assert_eq!(query_rows(154, 0, 160, None), Some(154..155));
        assert_eq!(query_rows(160, 20, 160, None), None);
    }

    #[test]
    fn prefix_walk_snaps_to_char_boundaries() {
        // '┐' (E2 94 90) vs '│' (E2 94 82): the walk stops on the third byte
        let old = "```\n┌─a─┐\n```\n";
        let new = "```\n┌─a─│\n```\n";
        let e = edit(old, new).expect("texts differ");
        assert!(old.is_char_boundary(e.start_byte), "start={}", e.start_byte);
        assert!(
            old.is_char_boundary(e.old_end_byte),
            "old_end={}",
            e.old_end_byte
        );
        assert!(
            new.is_char_boundary(e.new_end_byte),
            "new_end={}",
            e.new_end_byte
        );
    }

    #[test]
    fn suffix_walk_snaps_to_char_boundaries() {
        // '─' (E2 94 80) and '一' (E4 B8 80) share their trailing byte, so the
        // backwards walk stops inside both chars
        let old = "x─";
        let new = "x一";
        let e = edit(old, new).expect("texts differ");
        assert!(
            old.is_char_boundary(e.old_end_byte),
            "old_end={}",
            e.old_end_byte
        );
        assert!(
            new.is_char_boundary(e.new_end_byte),
            "new_end={}",
            e.new_end_byte
        );
    }

    #[test]
    fn identical_text_is_no_edit() {
        assert!(edit("a─b", "a─b").is_none());
    }
}
