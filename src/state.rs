//! Per-buffer compiled state: delimiter sets, union scan regexes,
//! skip evaluator, caches, options snapshot and the timeout budget
//! (port of matchup#loader + matchup#perf).

use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::time::Instant;

use fancy_regex::Regex;
use mlua::{Table, Value};
use nvim_oxi::api::Buffer;
use nvim_oxi::Array;

use crate::skip::{compile_buffer_skip, MidSkip, SkipKind, SyntaxConstraint};
use crate::vimregex::{self, translate_buffer, BufferOpts, CharClasses};
use crate::words::*;

// ---------------------------------------------------------------------------
// Compiled patterns
// ---------------------------------------------------------------------------

pub type SharedRegex = Rc<Regex>;
#[derive(Clone)]
pub enum CheckedPrefix {
    Lookbehind {
        regex: SharedRegex,
        negated: bool,
    },
    MatchStart {
        prefix: SharedRegex,
        whole: SharedRegex,
    },
}
pub type PrefixChecks = Vec<CheckedPrefix>;
type CheckedPattern = (SharedRegex, PrefixChecks, String);

/// A compiled delimiter word (one of open/mid/close of a set).
pub struct CompiledWord {
    /// The vim-regex source (regextwo word).
    pub vim: String,
    /// Translated main pattern (no captures), for union scans.
    pub main: String,
    pub max_bytes: Option<usize>,
    pub(crate) start: vimregex::StartHint,
    /// Compiled main pattern; None when translation/compilation failed
    /// (the word is then disabled).
    pub scan: Option<SharedRegex>,
    /// Compiled pattern with capture groups, for classification.
    pub classify: Option<SharedRegex>,
    /// Prefix-check obligations: (compiled `(?:X)\z`, negated).
    pub checks: PrefixChecks,
    /// Classification variant with hlend processing applied
    /// (only when the word has the hlend flag).
    pub hlend_classify: Option<SharedRegex>,
    pub hlend_checks: PrefixChecks,
    pub has_hlend: bool,
    pub(crate) syntax: Option<SyntaxConstraint>,
    /// Bytes a match of this word can start with; None = undetermined
    /// (the word is a classify candidate at every position).
    pub first: Option<vimregex::FirstBytes>,
    /// Lookaround-free over-approximation for the DFA scan union
    /// (`regex` crate); None when the word cannot be scan-translated.
    pub fast: Option<Rc<regex::Regex>>,
    /// Mandatory literal prefix of matches (string, case-insensitive):
    /// cheap filter before the anchored classify regex.
    pub lit_prefix: Option<(String, bool)>,
    /// Literals that must occur in the line prefix before a match for the
    /// positive prefix-check obligations to hold; a cheap pre-filter that
    /// skips the anchored capture regex entirely.
    pub req_lits: Vec<String>,
    pub hlend_req_lits: Vec<String>,
}

impl CompiledWord {
    pub(crate) fn classifier(&self, highlighting: bool) -> Option<(&Regex, &PrefixChecks)> {
        if let Some(hlend) = self.hlend_classify.as_deref().filter(|_| highlighting) {
            return Some((hlend, &self.hlend_checks));
        }
        Some((self.classify.as_deref()?, &self.checks))
    }

    /// Recognize exact, context-free ASCII punctuation after translation.
    /// Escapes in Vim and Rust differ, so inspect the Rust pattern here.
    pub fn punctuation(&self) -> Option<u8> {
        if self.classify.is_none() || !self.checks.is_empty() || self.has_hlend {
            return None;
        }
        let pat = self.main.strip_prefix("(?i)").unwrap_or(&self.main);
        match pat.as_bytes() {
            [b] if b.is_ascii_punctuation() && !regex::escape(pat).starts_with('\\') => Some(*b),
            [b'\\', b] if b.is_ascii_punctuation() => Some(*b),
            _ => None,
        }
    }
}

pub struct CompiledSet {
    pub open: CompiledWord,
    pub mids: Vec<CompiledWord>,
    pub close: CompiledWord,
    pub punctuation: Option<(u8, u8)>,
    pub(crate) pair_plan: OnceCell<Option<crate::engine::ScanPlan>>,
    pub(crate) mid_plans: [OnceCell<Option<crate::engine::ScanPlan>>; 2],
}

impl CompiledSet {
    pub fn word(&self, side: Side, mid_id: usize) -> Option<&CompiledWord> {
        match side {
            Side::Open => Some(&self.open),
            Side::Close => Some(&self.close),
            Side::Mid => self.mids.get(mid_id - 1),
        }
    }
}

pub struct Union {
    /// Lookaround-free DFA union (over-approximate positions; classify
    /// filters exactly): used for Next/Prev multi-line scans.
    fast: Option<Rc<regex::Regex>>,
    unmarked: Option<Unmarked>,
    /// Fancy union of the words that could not be scan-translated.
    pub exotic: Option<SharedRegex>,
}

/// Dropping lookbehinds can turn a tag or heredoc name into a match at
/// nearly every byte. Without its required marker no such word can start.
struct Unmarked {
    markers: Vec<String>,
    remaining: Option<Rc<regex::Regex>>,
}

impl Union {
    pub(crate) fn fast_for(&self, line: &str, through: usize) -> Option<&regex::Regex> {
        if let Some(filter) = &self.unmarked {
            let prefix = &line.as_bytes()[..through.min(line.len())];
            if !filter
                .markers
                .iter()
                .any(|m| memchr::memmem::find(prefix, m.as_bytes()).is_some())
            {
                return filter.remaining.as_deref();
            }
        }
        self.fast.as_deref()
    }
}

/// A (set, side, word) slot, for classify candidate dispatch.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct WordRef {
    pub set: usize,
    pub side: Side,
    pub mid_id: usize,
}

/// Classify candidates indexed by the first byte at the hit position.
pub struct Dispatch {
    pub by_byte: Vec<Vec<WordRef>>,
    /// All words in classify order, for positions with no byte (EOL).
    pub all: Vec<WordRef>,
    /// Longest possible match in this group. None includes unbounded words.
    pub max_bytes: Option<usize>,
    /// Exact byte set when every alternative matches a single punctuation byte.
    pub punctuation: Option<vimregex::FirstBytes>,
    union: OnceCell<Union>,
}

pub(crate) struct MidRule {
    pub syntax: Option<SharedRegex>,
    pub word: Option<SharedRegex>,
    pub skip: Option<MidSkip>,
}

pub struct BufCompiled {
    /// Lives exactly as long as the patterns used to classify its entries.
    pub(crate) surround_memo: RefCell<SurroundMemo>,
    pub(crate) has_syntax_constraints: bool,
    pub(crate) mid_rules: Vec<MidRule>,
    pub(crate) mid_default: Option<MidSkip>,
    pub lists: DelimLists,
    pub sets: Vec<CompiledSet>,
    dispatch: [OnceCell<Dispatch>; SideQuery::ALL.len()],
    pub classes: Rc<CharClasses>,
    class_inputs: ClassInputs,
    pub ignorecase: bool,
    pub skip: SkipKind,
    /// Raw rules determine which character options we need to recheck.
    rules_hash: u64,
    /// Highlight reuse also depends on the resolved character classes.
    pub src_hash: u64,
}

impl BufCompiled {
    /// Most highlights only use BothAll. Construct each dispatch table on
    /// demand, in the same order as the original match_words alternatives.
    pub(crate) fn dispatch(&self, query: SideQuery) -> &Dispatch {
        self.dispatch[query as usize].get_or_init(|| Dispatch::new(&self.sets, query))
    }
}

// ---------------------------------------------------------------------------
// Options / perf
// ---------------------------------------------------------------------------

/// Snapshot of the g:matchup_* options used by the engine.
#[derive(Clone, Debug)]
pub struct GOpts {
    pub delim_noskips: i64,
    pub delim_nomids: bool,
    pub delim_stopline: usize,
    pub delim_count_fail: bool,
    pub delim_count_max: usize,
    pub matchparen_enabled: bool,
    pub matchparen_stopline: usize,
    pub matchparen_timeout: f64,
    pub matchparen_insert_timeout: f64,
    pub matchparen_singleton: bool,
    pub matchparen_offscreen_method: String,
    pub matchparen_start_sign: String,
    pub matchparen_end_sign: String,
    pub matchparen_pumvisible: i64,
    pub matchparen_nomode: String,
    pub matchparen_deferred: bool,
    pub matchparen_deferred_show_delay: i64,
    pub matchparen_deferred_hide_delay: i64,
    pub matchparen_deferred_fade_time: i64,
    pub matchparen_hi_background: bool,
    pub motion_cursor_end: bool,
    pub motion_override_npercent: i64,
    pub motion_keepjumps: bool,
    pub text_obj_linewise_operators: Vec<String>,
    pub ts_enabled: bool,
    pub ts_disabled: Vec<String>,
    pub ts_stopline: usize,
    /// Fall back to the classic engine for buffers with more than this many
    /// lines (0 = no limit). Avoid parsing oversized files on the first lookup.
    pub ts_max_lines: usize,
    pub ts_enable_quotes: bool,
    pub ts_include_match_words: bool,
    pub ts_disable_virtual_text: bool,
    // activation gates (previously g:matchup_{mappings,motion,text_obj}_enabled)
    pub mappings_enabled: bool,
    pub motion_enabled: bool,
    pub text_obj_enabled: bool,
    pub matchparen_offscreen_scrolloff: i64,
    /// Disable matchup entirely for buffers with more than this many lines
    /// (0 = no limit). A guard against pathological cost on very large files.
    pub max_lines: usize,
    /// `g:matchup_matchpref` equivalent: filetype -> pref id -> bool.
    pub matchpref: HashMap<String, HashMap<String, bool>>,
}

impl Default for GOpts {
    fn default() -> GOpts {
        GOpts {
            delim_noskips: 0,
            delim_nomids: false,
            delim_stopline: 1500,
            delim_count_fail: false,
            delim_count_max: 8,
            matchparen_enabled: true,
            matchparen_stopline: 400,
            matchparen_timeout: 300.0,
            matchparen_insert_timeout: 60.0,
            matchparen_singleton: false,
            matchparen_offscreen_method: "status".to_string(),
            matchparen_offscreen_scrolloff: 0,
            matchparen_start_sign: "\u{25B6}".to_string(),
            matchparen_end_sign: "\u{25C0}".to_string(),
            matchparen_pumvisible: 1,
            matchparen_nomode: String::new(),
            matchparen_deferred: false,
            matchparen_deferred_show_delay: 50,
            matchparen_deferred_hide_delay: 700,
            matchparen_deferred_fade_time: 0,
            matchparen_hi_background: false,
            motion_cursor_end: true,
            motion_override_npercent: 6,
            motion_keepjumps: false,
            text_obj_linewise_operators: vec!["d".to_string(), "y".to_string()],
            ts_enabled: false,
            ts_disabled: Vec::new(),
            ts_stopline: 400,
            ts_max_lines: 2000,
            ts_enable_quotes: true,
            ts_include_match_words: false,
            ts_disable_virtual_text: false,
            mappings_enabled: true,
            motion_enabled: true,
            text_obj_enabled: true,
            max_lines: 0,
            matchpref: HashMap::new(),
        }
    }
}

// --- setup(opts) parsing helpers -------------------------------------------
//
// Configuration is supplied only through `require('matchup_rs').setup{...}`
// (a nested Lua table). Each field is optional and layered over the defaults
// above; there is deliberately no `g:matchup_*` fallback.

/// Accept the numeric flags used by Vim and real Lua booleans. mlua's
/// ordinary bool conversion treats zero as true, as in Lua itself.
pub(crate) fn as_flag(v: Value) -> Option<bool> {
    match v {
        Value::Boolean(b) => Some(b),
        Value::Integer(i) => Some(i != 0),
        Value::Number(n) => Some(n != 0.0),
        _ => None,
    }
}

pub(crate) fn flag(d: &Table, key: &str) -> Option<bool> {
    as_flag(d.raw_get(key).ok()?)
}

/// True when nvim is new enough for the treesitter default (upstream gates on
/// 0.11.2). Evaluated once per setup() call.
fn ts_default_enabled() -> bool {
    crate::nvimrs::call_fn_as::<i64>(
        "has",
        &Array::from_iter([crate::nvimrs::literal(c"nvim-0.11.2")]),
    )
    .unwrap_or(0)
        != 0
}

impl GOpts {
    /// Layer the `setup(opts)` table over `base` (normally `GOpts::default()`).
    pub fn from_opts(opts: Option<&Table>) -> GOpts {
        let mut g = GOpts {
            ts_enabled: ts_default_enabled(),
            ..GOpts::default()
        };
        let opts = match opts {
            Some(o) => o,
            None => return g,
        };

        if let Some(v) = flag(opts, "mappings") {
            g.mappings_enabled = v;
        }

        if let Ok(v) = opts.raw_get::<i64>("max_lines") {
            g.max_lines = v.max(0) as usize;
        }

        if let Ok(mp) = opts.raw_get::<Table>("matchpref") {
            for (ft, inner) in mp.pairs::<String, Table>().flatten() {
                let m = g.matchpref.entry(ft).or_default();
                for (id, v) in inner.pairs::<String, Value>().flatten() {
                    if let Some(b) = as_flag(v) {
                        m.insert(id, b);
                    }
                }
            }
        }

        if let Ok(d) = opts.raw_get::<Table>("delim") {
            if let Ok(v) = d.raw_get::<i64>("noskips") {
                g.delim_noskips = v;
            }
            if let Some(v) = flag(&d, "nomids") {
                g.delim_nomids = v;
            }
            if let Ok(v) = d.raw_get::<i64>("stopline") {
                g.delim_stopline = v.max(0) as usize;
            }
            if let Some(v) = flag(&d, "count_fail") {
                g.delim_count_fail = v;
            }
            if let Ok(v) = d.raw_get::<i64>("count_max") {
                g.delim_count_max = v.max(0) as usize;
            }
        }

        if let Ok(d) = opts.raw_get::<Table>("matchparen") {
            if let Some(v) = flag(&d, "enable") {
                g.matchparen_enabled = v;
            }
            if let Ok(v) = d.raw_get::<i64>("stopline") {
                g.matchparen_stopline = v.max(0) as usize;
            }
            if let Ok(v) = d.raw_get::<f64>("timeout") {
                g.matchparen_timeout = v;
            }
            if let Ok(v) = d.raw_get::<f64>("insert_timeout") {
                g.matchparen_insert_timeout = v;
            }
            if let Some(v) = flag(&d, "singleton") {
                g.matchparen_singleton = v;
            }
            if let Some(v) = flag(&d, "pumvisible") {
                g.matchparen_pumvisible = v as i64;
            }
            if let Ok(v) = d.raw_get::<String>("nomode") {
                g.matchparen_nomode = v;
            }
            if let Some(v) = flag(&d, "hi_background") {
                g.matchparen_hi_background = v;
            }
            if let Ok(v) = d.raw_get::<String>("start_sign") {
                g.matchparen_start_sign = v;
            }
            if let Ok(v) = d.raw_get::<String>("end_sign") {
                g.matchparen_end_sign = v;
            }
            if let Some(v) = flag(&d, "deferred") {
                g.matchparen_deferred = v;
            }
            if let Ok(v) = d.raw_get::<i64>("deferred_show_delay") {
                g.matchparen_deferred_show_delay = v;
            }
            if let Ok(v) = d.raw_get::<i64>("deferred_hide_delay") {
                g.matchparen_deferred_hide_delay = v;
            }
            if let Ok(v) = d.raw_get::<i64>("deferred_fade_time") {
                g.matchparen_deferred_fade_time = v;
            }
            // offscreen: `false` disables; a table sets method/scrolloff.
            if let Ok(ov) = d.raw_get::<Value>("offscreen") {
                if as_flag(ov.clone()) == Some(false) {
                    g.matchparen_offscreen_method = String::new();
                    g.matchparen_offscreen_scrolloff = 0;
                } else if let Value::Table(od) = ov {
                    // A provided table replaces the default entirely; an
                    // absent `method` disables offscreen (as in vim-matchup).
                    g.matchparen_offscreen_method =
                        od.raw_get::<String>("method").ok().unwrap_or_default();
                    if let Ok(s) = od.raw_get::<i64>("scrolloff") {
                        g.matchparen_offscreen_scrolloff = s;
                    }
                }
            }
        }

        if let Ok(d) = opts.raw_get::<Table>("motion") {
            if let Some(v) = flag(&d, "enable") {
                g.motion_enabled = v;
            }
            if let Some(v) = flag(&d, "cursor_end") {
                g.motion_cursor_end = v;
            }
            if let Ok(v) = d.raw_get::<i64>("override_Npercent") {
                g.motion_override_npercent = v;
            }
            if let Some(v) = flag(&d, "keepjumps") {
                g.motion_keepjumps = v;
            }
        }

        if let Ok(d) = opts.raw_get::<Table>("text_obj") {
            if let Some(v) = flag(&d, "enable") {
                g.text_obj_enabled = v;
            }
            if let Ok(v) = d.raw_get::<Vec<String>>("linewise_operators") {
                g.text_obj_linewise_operators = v;
            }
        }

        // treesitter: default `enable` follows has('nvim-0.11.2') even when the
        // group is omitted, so an explicit setup{} matches upstream behavior.
        if let Ok(d) = opts.raw_get::<Table>("treesitter") {
            g.ts_enabled = flag(&d, "enable").unwrap_or(g.ts_enabled);
            if let Ok(v) = d.raw_get::<Vec<String>>("disabled") {
                g.ts_disabled = v;
            }
            if let Ok(v) = d.raw_get::<i64>("stopline") {
                g.ts_stopline = v.max(0) as usize;
            }
            if let Ok(v) = d.raw_get::<i64>("max_lines") {
                g.ts_max_lines = v.max(0) as usize;
            }
            if let Some(v) = flag(&d, "enable_quotes") {
                g.ts_enable_quotes = v;
            }
            if let Some(v) = flag(&d, "include_match_words") {
                g.ts_include_match_words = v;
            }
            if let Some(v) = flag(&d, "disable_virtual_text") {
                g.ts_disable_virtual_text = v;
            }
        }

        g
    }
}

/// Aggregate timings for :MatchupShowTimes. The timer itself is local to
/// each invocation, so a reentrant expression cannot overwrite its start.
#[derive(Default)]
pub struct Perf {
    pub times: RefCell<HashMap<(&'static str, &'static str), TimeEntry>>,
}

pub struct Timer<'a> {
    perf: &'a Perf,
    start: Instant,
    context: &'static str,
}

#[derive(Clone, Debug)]
pub struct TimeEntry {
    pub maximum: f64,
    pub emavg: f64,
    pub last: f64,
}

const ALPHA: f64 = 2.0 / (10.0 + 1.0);

impl Perf {
    pub fn tic(&self, context: &'static str) -> Timer<'_> {
        Timer {
            perf: self,
            start: Instant::now(),
            context,
        }
    }
}

impl Timer<'_> {
    pub fn toc(&self, state: &'static str) {
        let elapsed = self.start.elapsed().as_secs_f64();
        let key = (self.context, state);
        let mut times = self.perf.times.borrow_mut();
        match times.get_mut(&key) {
            Some(e) => {
                if elapsed > e.maximum {
                    e.maximum = elapsed;
                }
                e.last = elapsed;
                e.emavg = ALPHA * elapsed + (1.0 - ALPHA) * e.emavg;
            }
            None => {
                times.insert(
                    key,
                    TimeEntry {
                        maximum: elapsed,
                        emavg: elapsed,
                        last: elapsed,
                    },
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Global state
// ---------------------------------------------------------------------------

/// Per-buffer filetype rules and the inputs they were derived from.
#[derive(Default, Clone)]
pub struct FtConfig {
    pub match_words: Option<String>,
    pub match_skip: Option<String>,
    pub(crate) base_words: Option<String>,
    pub(crate) base_skip: Option<String>,
    pub midmap: Option<Vec<(String, String)>>,
    pub nomatchpairs: bool,
    /// Per-buffer matchparen override (tex+vimtex disables it).
    pub matchparen_enabled: Option<bool>,
    /// Per-buffer highlight timeout override (OCaml).
    pub matchparen_timeout: Option<i64>,
}

impl FtConfig {
    /// A later buffer-local assignment takes precedence over FileType rules.
    fn input<'a>(
        buf: i32,
        name: &str,
        base: Option<&str>,
        derived: Option<&'a str>,
    ) -> Cow<'a, str> {
        let current = crate::nvimrs::Scope::Buffer(buf).text(name);
        if let Some(value) = derived {
            if current.as_deref() == base {
                return Cow::Borrowed(value);
            }
        }
        match current {
            Some(value) => Cow::Owned(value),
            None => Cow::Borrowed(""),
        }
    }

    pub(crate) fn words(&self, buf: i32) -> Cow<'_, str> {
        Self::input(
            buf,
            "match_words",
            self.base_words.as_deref(),
            self.match_words.as_deref(),
        )
    }

    pub(crate) fn skip(&self, buf: i32) -> Cow<'_, str> {
        Self::input(
            buf,
            "match_skip",
            self.base_skip.as_deref(),
            self.match_skip.as_deref(),
        )
    }
}

pub struct State {
    pub bufs: RefCell<HashMap<i32, Rc<BufCompiled>>>,
    pub regex_cache: RefCell<HashMap<String, SharedRegex>>,
    /// Cache for lookaround-free `regex`-crate scan patterns.
    pub fast_cache: RefCell<HashMap<String, Rc<regex::Regex>>>,
    /// Translation cache: (pattern, word, ignorecase, captures, scan).
    pub trans_cache: RefCell<HashMap<TransKey, vimregex::Translated>>,
    /// Protect evaluation of b:match_words against recursive plugin calls.
    evaluating_words: RefCell<HashSet<i32>>,

    pub matchparen: RefCell<crate::matchparen::MatchParenState>,
    pub(crate) keymaps: RefCell<crate::keymaps::Keymaps>,
    pub(crate) runtime: OnceCell<crate::lua::Runtime>,
    pub perf: Perf,
    pub ts: RefCell<crate::treesitter::TsState>,
    /// Configuration supplied via `require('matchup_rs').setup{...}`. Shared via
    /// `Rc` so `gopts()` is a refcount bump, not a deep clone, on every op.
    pub gopts: RefCell<Rc<GOpts>>,
    /// Per-buffer filetype config derived by the native ftplugin (replaces
    /// the `b:match_*` / `b:matchup_*` buffer variables).
    pub ft_config: RefCell<HashMap<i32, Rc<FtConfig>>>,
    /// One-time vimscript activation guard (highlight groups, commands, ...).
    pub activated: Cell<bool>,
    /// Effective cursor position used while evaluating a raw `b:match_skip`
    /// expression at a candidate delimiter (replaces vimscript `s:eff_curpos`).
    pub eff_curpos: Cell<(i64, i64)>,
    /// Lazily fetched text for the current buffer revision.
    pub snapshot: RefCell<Option<Rc<crate::lines::Lines>>>,
}

type TransKey = (String, BufferOpts);

#[derive(Default)]
pub(crate) struct SurroundMemo {
    pub tick: u32,
    pub synmaxcol: i64,
    /// The grammar can change while the buffer text and matchpairs stay the same.
    pub tree: std::rc::Weak<crate::treesitter::BufTree>,
    pub entries: HashMap<MemoKey, Option<Rc<crate::engine::SurroundSeed>>>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct MemoKey {
    pub pos: crate::types::Pos,
    pub mode: char,
    pub local: bool,
    pub stopline: usize,
    pub check_skip: Option<bool>,
}

impl State {
    pub fn new() -> State {
        State {
            bufs: RefCell::new(HashMap::new()),
            regex_cache: RefCell::new(HashMap::new()),
            fast_cache: RefCell::new(HashMap::new()),
            trans_cache: RefCell::new(HashMap::new()),
            evaluating_words: RefCell::default(),
            matchparen: RefCell::new(Default::default()),
            keymaps: RefCell::default(),
            runtime: OnceCell::new(),
            perf: Perf::default(),
            ts: RefCell::new(Default::default()),
            gopts: RefCell::new(Rc::new(GOpts::default())),
            ft_config: RefCell::new(HashMap::new()),
            activated: Cell::new(false),
            eff_curpos: Cell::new((1, 1)),
            snapshot: RefCell::new(None),
        }
    }

    pub fn reload(&self) {
        self.bufs.borrow_mut().clear();
        self.regex_cache.borrow_mut().clear();
        self.fast_cache.borrow_mut().clear();
        self.trans_cache.borrow_mut().clear();
        *self.snapshot.borrow_mut() = None;
        crate::treesitter::invalidate(self, None);
    }

    /// Drop all per-buffer caches (BufDelete/BufWipeout).
    pub fn drop_buf(&self, bufnr: i32) {
        self.bufs.borrow_mut().remove(&bufnr);
        self.ft_config.borrow_mut().remove(&bufnr);
        let snap_is_this = self
            .snapshot
            .borrow()
            .as_ref()
            .map(|s| s.bufnr() == bufnr)
            .unwrap_or(false);
        if snap_is_this {
            *self.snapshot.borrow_mut() = None;
        }
        crate::treesitter::invalidate(self, Some(bufnr));
    }

    /// Shared handle to the setup(opts) configuration - a cheap `Rc` clone.
    /// GOpts is treated as immutable; the rare toggles below copy-on-write.
    pub fn gopts(&self) -> Rc<GOpts> {
        Rc::clone(&self.gopts.borrow())
    }

    pub fn set_gopts(&self, g: GOpts) {
        self.bufs.borrow_mut().clear();
        self.ft_config.borrow_mut().clear();
        *self.gopts.borrow_mut() = Rc::new(g);
    }

    /// `:NoMatchParen` / `:DoMatchParen` runtime toggle (copy-on-write).
    pub fn set_matchparen_enabled(&self, on: bool) {
        let mut g = (**self.gopts.borrow()).clone();
        g.matchparen_enabled = on;
        *self.gopts.borrow_mut() = Rc::new(g);
    }

    /// The derived filetype config for `buf` (default when none was applied).
    pub fn ft_config(&self, buf: i32) -> Rc<FtConfig> {
        self.ft_config
            .borrow()
            .get(&buf)
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_ft_config(&self, buf: i32, cfg: FtConfig) {
        self.ft_config.borrow_mut().insert(buf, Rc::new(cfg));
    }

    pub fn set_ft_matchparen_enabled(&self, buf: i32, enabled: Option<bool>) {
        let mut map = self.ft_config.borrow_mut();
        let cfg = map.entry(buf).or_default();
        let mut c = (**cfg).clone();
        c.matchparen_enabled = enabled;
        *cfg = Rc::new(c);
    }

    /// Per-buffer matchparen enable override (None = use the global toggle).
    pub fn ft_matchparen_enabled(&self, buf: i32) -> Option<bool> {
        self.ft_config
            .borrow()
            .get(&buf)
            .and_then(|c| c.matchparen_enabled)
    }

    /// Per-buffer highlight timeout override (None = use the global timeout).
    pub fn ft_matchparen_timeout(&self, buf: i32) -> Option<i64> {
        self.ft_config
            .borrow()
            .get(&buf)
            .and_then(|c| c.matchparen_timeout)
    }

    /// Effective position for raw `b:match_skip` evaluation.
    pub fn eff_pos(&self) -> (i64, i64) {
        self.eff_curpos.get()
    }

    pub fn set_eff_pos(&self, lnum: i64, cnum: i64) {
        self.eff_curpos.set((lnum, cnum));
    }

    pub fn is_activated(&self) -> bool {
        self.activated.get()
    }

    pub fn set_activated(&self) {
        self.activated.set(true);
    }

    /// Translate + compile with the shared cache.
    pub fn compile(&self, pattern: &str, opts: impl Into<BufferOpts>) -> Option<SharedRegex> {
        // Translate (cheap, deterministic) then look up the compiled regex
        // by its translated pattern string.
        let t = self.translate_cached(pattern, opts)?;
        if !t.prefix_checks.is_empty() {
            // Callers that cannot honor prefix checks must not use this
            // path; they use compile_word/compile_checked instead.
            return None;
        }
        self.compile_fancy(&t.pattern)
    }

    /// Translate with a cache keyed by pattern and options.
    pub fn translate_cached(
        &self,
        pattern: &str,
        opts: impl Into<BufferOpts>,
    ) -> Option<vimregex::Translated> {
        let key = (pattern.to_string(), opts.into());
        if let Some(t) = self.trans_cache.borrow().get(&key) {
            return Some(t.clone());
        }
        let t = translate_buffer(pattern, &key.1).ok()?;
        cache_put(&self.trans_cache, key, t.clone());
        Some(t)
    }

    /// Compile (and cache) a fancy-regex pattern by its translated form.
    pub fn compile_fancy(&self, pattern: &str) -> Option<SharedRegex> {
        {
            let cache = self.regex_cache.borrow();
            if let Some(r) = cache.get(pattern) {
                return Some(Rc::clone(r));
            }
        }
        let re = Rc::new(Regex::new(pattern).ok()?);
        cache_put(&self.regex_cache, pattern.to_owned(), Rc::clone(&re));
        Some(re)
    }

    /// Compile (and cache) a lookaround-free scan pattern for the DFA.
    pub fn compile_fast(&self, pattern: &str) -> Option<Rc<regex::Regex>> {
        {
            let cache = self.fast_cache.borrow();
            if let Some(r) = cache.get(pattern) {
                return Some(r.clone());
            }
        }
        let r = Rc::new(regex::Regex::new(pattern).ok()?);
        cache_put(&self.fast_cache, pattern.to_owned(), Rc::clone(&r));
        Some(r)
    }

    /// Compile a pattern that may carry prefix-check obligations.
    /// Returns (compiled main, checks, main pattern string).
    pub fn compile_checked(
        &self,
        pattern: &str,
        opts: impl Into<BufferOpts>,
    ) -> Option<CheckedPattern> {
        let t = self.translate_cached(pattern, opts)?;
        let main = self.compile_fancy(&t.pattern)?;
        let mut checks = Vec::with_capacity(t.prefix_checks.len());
        for c in &t.prefix_checks {
            let anchored = format!(r"(?:{})\z", c.pattern);
            let prefix = self.compile_fancy(&anchored)?;
            checks.push(if c.shifts_start {
                // \K reports the visible start chosen while matching the
                // entire expression, including any suffix lookahead.
                let whole = self.compile_fancy(&format!(r"{}\K{}", c.pattern, t.pattern))?;
                CheckedPrefix::MatchStart { prefix, whole }
            } else {
                CheckedPrefix::Lookbehind {
                    regex: prefix,
                    negated: c.neg,
                }
            });
        }
        Some((main, checks, t.pattern))
    }
}

/// Backreference substitution can generate a different regex for each tag
/// in a document. Bound the global reuse caches. Active buffers retain their
/// own Rc handles even after eviction.
fn cache_put<K: Eq + Hash, V>(cache: &RefCell<HashMap<K, V>>, key: K, value: V) {
    const CAPACITY: usize = 512;
    let mut cache = cache.borrow_mut();
    if cache.len() >= CAPACITY {
        cache.clear();
    }
    cache.insert(key, value);
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Buffer compilation
// ---------------------------------------------------------------------------

fn buf_option(buf: &Buffer, name: &str) -> String {
    crate::nvimrs::option_string(name, buf.handle(), 0).unwrap_or_default()
}

/// Read only the options that can affect the buffer's rules. Plain
/// matchpairs use none of them. Derive the dependencies at compile time
/// so cache hits don't have to parse or scan the patterns again.
#[derive(Default)]
struct ClassInputs {
    keyword: Option<(String, bool)>,
    identifier: Option<String>,
    filename: Option<String>,
    printable: Option<String>,
}

fn keyword_options(buf: &Buffer) -> (String, bool) {
    let lisp = crate::nvimrs::get_option_as("lisp", buf.handle(), 0).unwrap_or(false);
    (buf_option(buf, "iskeyword"), lisp)
}

impl ClassInputs {
    fn load<'a>(buf: &Buffer, rules: impl Iterator<Item = &'a str>) -> Self {
        let mut inputs = Self::default();
        for rule in rules {
            // Conservative even inside bracket classes and quoted text.
            let mut bytes = rule.bytes();
            while let Some(b) = bytes.next() {
                if b != b'\\' {
                    continue;
                }
                let class = match bytes.next() {
                    Some(b'_') => bytes.next(),
                    other => other,
                };
                let option = |name| crate::nvimrs::option_string(name, 0, 0).unwrap_or_default();
                match class {
                    Some(b'<' | b'>' | b'k' | b'K') => {
                        inputs.keyword.get_or_insert_with(|| keyword_options(buf));
                    }
                    Some(b'f' | b'F') => {
                        inputs.filename.get_or_insert_with(|| option("isfname"));
                    }
                    Some(b'i' | b'I') => {
                        inputs.identifier.get_or_insert_with(|| option("isident"));
                    }
                    Some(b'p' | b'P') if crate::nvimrs::before_nvim_013() => {
                        inputs.printable.get_or_insert_with(|| option("isprint"));
                    }
                    _ => {}
                }
            }
        }
        inputs
    }

    fn current(&self, buf: &Buffer) -> bool {
        let same = |value: &Option<String>, name| {
            value
                .as_ref()
                .is_none_or(|v| crate::nvimrs::option_string(name, 0, 0).as_ref() == Some(v))
        };
        self.keyword
            .as_ref()
            .is_none_or(|v| &keyword_options(buf) == v)
            && same(&self.filename, "isfname")
            && same(&self.identifier, "isident")
            && same(&self.printable, "isprint")
    }

    fn compile(&self) -> CharClasses {
        let mut classes = CharClasses::default();
        if let Some((isk, lisp)) = &self.keyword {
            let mut table = [false; 256];
            table[b'-' as usize] = *lisp;
            classes.keyword = byte_class(isk, table, false);
        }
        classes.identifier = self.identifier.as_deref().map(word_class);
        // Neovim starts with all Latin-1 characters above the C1 control
        // range enabled for filenames and printing. Only 'isprint' (before
        // 0.13) leaves printable ASCII enabled regardless of exclusions.
        let mut latin = [false; 256];
        latin[160..].fill(true);
        classes.filename = self
            .filename
            .as_deref()
            .map(|s| byte_class(s, latin, false));
        classes.printable = self
            .printable
            .as_deref()
            .map(|s| byte_class(s, latin, true));
        classes
    }
}

pub fn word_class(isk: &str) -> String {
    byte_class(isk, [false; 256], false)
}

/// The configurable part of each character class is a byte table. Process entries
/// in order so a later inclusion can undo an exclusion. Comma is a literal
/// when an item is expected, including at the end of a range.
fn byte_class(isk: &str, mut table: [bool; 256], printable: bool) -> String {
    fn code(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<u8> {
        let ch = chars.next()?;
        if !ch.is_ascii_digit() {
            return u8::try_from(ch).ok();
        }
        let mut value = ch as u8 - b'0';
        while let Some(d) = chars.next_if(char::is_ascii_digit) {
            value = value.checked_mul(10)?.checked_add(d as u8 - b'0')?;
        }
        Some(value)
    }

    let mut chars = isk.chars().peekable();
    while let Some(&ch) = chars.peek() {
        let exclude = ch == '^' && chars.clone().nth(1).is_some();
        if exclude {
            chars.next();
        }
        let Some(first) = code(&mut chars) else { break };
        if chars.next_if_eq(&'-').is_some() {
            let Some(last) = code(&mut chars) else { break };
            if first <= last {
                table[first as usize..=last as usize].fill(!exclude);
            }
        } else if first == b'@' {
            // Latin-1 letters accepted by Neovim's @ shorthand.
            for range in [
                65..=90,
                97..=122,
                181..=181,
                192..=214,
                216..=246,
                248..=255,
            ] {
                table[range].fill(!exclude);
            }
        } else {
            table[first as usize] = !exclude;
        }
        if chars.next_if_eq(&',').is_none() {
            break;
        }
        while chars.next_if_eq(&' ').is_some() {}
    }
    if printable {
        table[32..=126].fill(true);
    }
    let mut out = String::from("[");
    let mut i = 1;
    while i < table.len() {
        if table[i] {
            let first = i;
            while i + 1 < table.len() && table[i + 1] {
                i += 1;
            }
            push_class_char(&mut out, first as u32);
            if first != i {
                out.push('-');
                push_class_char(&mut out, i as u32);
            }
        }
        i += 1;
    }
    if out.len() == 1 {
        // A valid empty class also works in zero-width word assertions.
        out.push_str(r"\x00&&[^\x00]");
    }
    out.push(']');
    out
}

fn push_class_char(out: &mut String, c: u32) {
    match c {
        0..=0x7F => {
            let ch = c as u8 as char;
            match ch {
                ']' | '\\' | '^' | '-' | '[' => {
                    out.push('\\');
                    out.push(ch);
                }
                ' ' => out.push_str(r"\ "),
                _ => out.push(ch),
            }
        }
        _ => out.push_str(&format!("\\u{{{c:X}}}")),
    }
}

/// Expressions may depend on cursor position or buffer-local variables.
fn eval_match_words(state: &State, buf: &Buffer, expr: &str) -> String {
    let h = buf.handle();
    if !state.evaluating_words.borrow_mut().insert(h) {
        return String::new();
    }
    let mut win = nvim_oxi::api::get_current_win();
    let saved = win.get_cursor().ok();
    let words = crate::nvimrs::eval_string(expr).unwrap_or_default();
    if let Some(pos) = saved {
        if win.get_cursor().ok() != Some(pos)
            && win.get_buf().is_ok_and(|current| current.handle() == h)
        {
            let _ = win.set_cursor(pos.0, pos.1);
        }
    }
    state.evaluating_words.borrow_mut().remove(&h);
    words
}

/// How the treesitter engine modifies the classic match_words load
/// (loader.vim:24-33): None = TS inactive, NoWords = drop match_words,
/// Filter = keep only punctuation-only sets.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum TsWords {
    None,
    NoWords,
    Filter,
}

/// Share the compiled patterns without holding the map borrow across
/// calls to Neovim or user expressions (which may re-enter this plugin).
pub(crate) fn ensure_buf(ctx: &crate::engine::Ctx, ts_words: TsWords) -> Rc<BufCompiled> {
    let (state, buf) = (ctx.state, &ctx.buf);
    let h = buf.handle();

    let ftc = state.ft_config(h);
    let mut match_words = if ts_words == TsWords::NoWords {
        Cow::Borrowed("")
    } else {
        ftc.words(h)
    };
    if !match_words.is_empty() && !match_words.contains(':') {
        // User ftplugins may provide a Vimscript expression (loader.vim:97).
        match_words = Cow::Owned(eval_match_words(state, buf, &match_words));
        ctx.revalidate();
    }
    let matchpairs = buf_option(buf, "matchpairs");
    let ignorecase = crate::nvimrs::Scope::Buffer(h)
        .number("match_ignorecase")
        .is_some_and(|v| v != 0);
    let match_skip = ftc.skip(h);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (
        &match_words,
        &matchpairs,
        &match_skip,
        &ftc.midmap,
        ftc.nomatchpairs,
        ignorecase,
        ts_words,
    )
        .hash(&mut hasher);
    let rules_hash = hasher.finish();

    let cached = state.bufs.borrow().get(&h).cloned();
    if let Some(bc) = cached {
        if bc.rules_hash == rules_hash && bc.class_inputs.current(buf) {
            return bc;
        }
    }

    if ts_words == TsWords::Filter {
        let kept: Vec<_> = vimregex::split_not_bslash(&match_words, ',')
            .into_iter()
            .filter(|s| {
                (3..=18).contains(&s.chars().count()) && s.bytes().all(|c| !c.is_ascii_alphabetic())
            })
            .collect();
        match_words = Cow::Owned(kept.join(","));
    }
    let mid_patterns = ftc
        .midmap
        .iter()
        .flatten()
        .flat_map(|(syn, word)| [syn.as_str(), word.as_str()]);
    let rules = [match_words.as_ref(), match_skip.as_ref()]
        .into_iter()
        .chain(mid_patterns);
    let class_inputs = ClassInputs::load(buf, rules);
    let classes = Rc::new(class_inputs.compile());
    classes.hash(&mut hasher);
    let lists = init_delim_lists(&ParseInput {
        match_words: &match_words,
        matchpairs: &matchpairs,
        nomatchpairs: ftc.nomatchpairs,
        midmap: ftc.midmap.clone(),
    });

    let opts_scan = BufferOpts {
        word: Rc::clone(&classes),
        ignorecase,
        captures: false,
        scan: false,
    };
    let opts_class = BufferOpts {
        word: Rc::clone(&classes),
        ignorecase,
        captures: true,
        scan: false,
    };

    let mut sets: Vec<CompiledSet> = Vec::with_capacity(lists.sets.len());
    for set in &lists.sets {
        let n_extra = set.regextwo.extra_list.len();
        let mk = |vim: &String, extra_idx: usize| -> CompiledWord {
            compile_word(
                state,
                vim,
                &opts_scan,
                &opts_class,
                extra_idx,
                &set.regextwo,
            )
        };
        let open = mk(&set.regextwo.open, 0);
        let mids: Vec<CompiledWord> = set
            .regextwo
            .mid_list
            .iter()
            .enumerate()
            .map(|(k, w)| mk(w, k + 1))
            .collect();
        let close = mk(&set.regextwo.close, n_extra.saturating_sub(1));
        let punctuation = open
            .punctuation()
            .zip(close.punctuation())
            .filter(|(a, b)| a != b && mids.is_empty() && set.regextwo.need_grp.is_empty());
        sets.push(CompiledSet {
            open,
            mids,
            close,
            punctuation,
            pair_plan: OnceCell::new(),
            mid_plans: Default::default(),
        });
    }

    let skip = compile_buffer_skip(&match_skip, &opts_scan);
    let mut mid_rules = Vec::new();
    let mut mid_default = None;
    if let Some(mm) = &lists.midmap {
        for (syntax, pat) in &mm.elements {
            mid_rules.push(MidRule {
                syntax: state.compile(syntax, &opts_scan),
                word: state.compile(pat, &opts_scan),
                skip: MidSkip::compile_buffer_skip1(syntax, pat, &opts_scan),
            });
        }
        mid_default = MidSkip::compile_buffer_skip2(&mm.strike, &opts_scan);
    }

    let compiled = Rc::new(BufCompiled {
        surround_memo: RefCell::default(),
        has_syntax_constraints: sets.iter().any(|s| {
            s.open.syntax.is_some()
                || s.close.syntax.is_some()
                || s.mids.iter().any(|word| word.syntax.is_some())
        }),
        mid_rules,
        mid_default,
        lists,
        sets,
        dispatch: Default::default(),
        classes,
        class_inputs,
        ignorecase,
        skip,
        rules_hash,
        src_hash: hasher.finish(),
    });
    state.bufs.borrow_mut().insert(h, Rc::clone(&compiled));
    compiled
}

impl Dispatch {
    fn new(sets: &[CompiledSet], query: SideQuery) -> Self {
        let mut by_byte = vec![Vec::new(); 256];
        let mut all = Vec::new();
        let mut punctuation = Some(vimregex::FirstBytes::empty());
        let mut max_bytes = Some(0);
        for (set, cset) in sets.iter().enumerate() {
            for &side in query.sides() {
                let count = if side == Side::Mid {
                    cset.mids.len()
                } else {
                    1
                };
                for mid_id in 1..=count {
                    let Some(word) = cset.word(side, mid_id) else {
                        continue;
                    };
                    if word.classify.is_none() || word.scan.is_none() || word.main.is_empty() {
                        continue;
                    }
                    max_bytes = max_bytes.zip(word.max_bytes).map(|(a, b)| a.max(b));
                    if let Some(bytes) = &mut punctuation {
                        if let Some(byte) = word.punctuation() {
                            bytes.insert(byte);
                        } else {
                            punctuation = None;
                        }
                    }
                    let slot = WordRef { set, side, mid_id };
                    all.push(slot);
                    for (byte, entries) in by_byte.iter_mut().enumerate() {
                        if word.first.is_none_or(|fb| fb.contains(byte as u8)) {
                            entries.push(slot);
                        }
                    }
                }
            }
        }
        Self {
            by_byte,
            all,
            punctuation,
            max_bytes,
            union: OnceCell::new(),
        }
    }

    /// Current lookups and direct punctuation scans need no union regexes.
    pub(crate) fn union(&self, ctx: &crate::engine::Ctx) -> &Union {
        self.union.get_or_init(|| {
            let sets = &ctx.compiled().sets;
            let words = self
                .all
                .iter()
                .filter_map(|slot| sets[slot.set].word(slot.side, slot.mid_id));
            Union::compile(ctx.state, words)
        })
    }
}

impl Union {
    fn compile<'a>(state: &State, words: impl Iterator<Item = &'a CompiledWord>) -> Self {
        let mut parts: Vec<&str> = Vec::new();
        let mut fast_parts: Vec<&str> = Vec::new();
        let mut exotic_parts: Vec<&str> = Vec::new();
        let mut markers = Vec::new();
        let mut remaining = Vec::new();
        for cw in words {
            parts.push(&cw.main);
            let Some(fast) = cw.fast.as_deref() else {
                exotic_parts.push(&cw.main);
                continue;
            };
            fast_parts.push(fast.as_str());
            let marker = match &cw.start {
                vimregex::StartHint::AfterByte(b) => char::from(*b).to_string(),
                vimregex::StartHint::Requires(s) => s.clone(),
                _ => {
                    remaining.push(fast.as_str());
                    continue;
                }
            };
            if !markers.contains(&marker) {
                markers.push(marker);
            }
        }
        let join = |ps: &[&str]| {
            ps.iter()
                .map(|p| format!("(?:{p})"))
                .collect::<Vec<_>>()
                .join("|")
        };
        let fast = if fast_parts.is_empty() {
            None
        } else {
            state.compile_fast(&join(&fast_parts))
        };
        let unmarked = if fast.is_none() || markers.is_empty() {
            None
        } else if remaining.is_empty() {
            Some(Unmarked {
                markers,
                remaining: None,
            })
        } else {
            state.compile_fast(&join(&remaining)).map(|re| Unmarked {
                markers,
                remaining: Some(re),
            })
        };
        let exotic = if fast.is_none() && !fast_parts.is_empty() {
            // A union may exceed the DFA size limit even if its parts compile.
            state.compile_fancy(&join(&parts))
        } else if exotic_parts.is_empty() {
            None
        } else {
            state.compile_fancy(&join(&exotic_parts))
        };
        Self {
            fast,
            unmarked,
            exotic,
        }
    }
}

fn compile_word(
    state: &State,
    vim: &str,
    opts_scan: &BufferOpts,
    opts_class: &BufferOpts,
    extra_idx: usize,
    two: &RegexTwo,
) -> CompiledWord {
    if vim.is_empty() {
        return CompiledWord {
            vim: String::new(),
            main: String::new(),
            max_bytes: None,
            start: Default::default(),
            scan: None,
            classify: None,
            checks: vec![],
            hlend_classify: None,
            hlend_checks: vec![],
            has_hlend: false,
            syntax: None,
            first: None,
            fast: None,
            lit_prefix: None,
            req_lits: vec![],
            hlend_req_lits: vec![],
        };
    }
    let (main, max_bytes, start, req_lits) = state
        .translate_cached(vim, opts_scan)
        .map(|t| {
            (
                t.pattern,
                t.max_bytes,
                t.start,
                positive_check_lits(&t.prefix_checks),
            )
        })
        .unwrap_or_default();
    let scan = if main.is_empty() {
        None
    } else {
        state.compile_fancy(&main)
    };
    let class_c = state.compile_checked(vim, opts_class);
    let (classify, checks) = match class_c {
        Some((re, checks, _)) => (Some(re), checks),
        None => (None, vec![]),
    };
    let first = vimregex::first_bytes(vim, opts_scan.ignorecase);
    let lit_prefix = vimregex::literal_prefix(vim, opts_class.ignorecase, 16);
    let fast = {
        let mut o = opts_scan.clone();
        o.scan = true;
        state
            .translate_cached(vim, &o)
            .and_then(|t| state.compile_fast(&t.pattern))
    };

    let extra = two.extra_list.get(extra_idx);
    let has_hlend = extra.is_some_and(|e| e.contains_key("hlend"));
    let syntax = extra
        .and_then(|e| e.get("syn"))
        .map(|arg| SyntaxConstraint::new(arg, opts_scan));
    let (hlend_classify, hlend_checks, hlend_req_lits) = if has_hlend {
        let p = process_hlend(vim, -1);
        match state.compile_checked(&p, opts_class) {
            Some((re, checks, _)) => {
                let lits = state
                    .translate_cached(&p, opts_class)
                    .map(|t| positive_check_lits(&t.prefix_checks))
                    .unwrap_or_default();
                (Some(re), checks, lits)
            }
            None => (None, vec![], vec![]),
        }
    } else {
        (None, vec![], vec![])
    };

    CompiledWord {
        vim: vim.to_string(),
        main,
        max_bytes,
        start,
        scan,
        classify,
        checks,
        hlend_classify,
        hlend_checks,
        has_hlend,
        syntax,
        first,
        fast,
        lit_prefix,
        req_lits,
        hlend_req_lits,
    }
}

/// Leading literal of a regex fragment, if any (stops at the first
/// metacharacter; escaped punctuation counts as that literal character).
fn leading_literal(pat: &str) -> Option<String> {
    if pat.contains('|') {
        return None;
    }
    let mut lit = String::new();
    let mut it = pat.chars();
    while let Some(c) = it.next() {
        match c {
            '\\' => {
                if let Some(e) = it.next() {
                    if e.is_ascii_punctuation() {
                        lit.push(e);
                        continue;
                    }
                }
                break;
            }
            '{' | '?' | '*' => {
                lit.pop();
                break;
            }
            '(' | ')' | '[' | ']' | '}' | '+' | '^' | '$' | '.' => break,
            _ => lit.push(c),
        }
    }
    if lit.is_empty() {
        None
    } else {
        Some(lit)
    }
}

/// Mandatory prefix literals implied by a pattern's positive prefix-check
/// obligations: none of them can match a line prefix lacking the literal.
fn positive_check_lits(checks: &[vimregex::PrefixCheck]) -> Vec<String> {
    let mut lits = Vec::new();
    for c in checks {
        if c.neg {
            continue;
        }
        if let Some(l) = leading_literal(&c.pattern) {
            lits.push(l);
        }
    }
    lits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_class_default() {
        let c = word_class("@,48-57,_,192-255");
        assert_eq!(c, r"[0-9A-Z_a-z\u{B5}\u{C0}-\u{FF}]");
    }

    #[test]
    fn word_class_vim_ft() {
        let c = word_class("@,48-57,_,192-255,#,:");
        assert!(c.contains('#'));
        assert!(c.contains(':'));
    }

    #[test]
    fn word_class_exclusion() {
        // keyword chars except digits
        let c = word_class("@,^48-57");
        let re = Regex::new(&c).unwrap();
        assert!(re.is_match("a").unwrap() && re.is_match("ü").unwrap());
        assert!(!re.is_match("5").unwrap());
    }

    #[test]
    fn word_class_preserves_order_and_literal_commas() {
        for (isk, present, absent) in [
            ("@,^a-z,a,_,48-57,^50-57", "aA_01", "z29"),
            ("@,,,_", "a,_", "0-"),
            ("@, 48-57,  _, ^a-z", "A_47", "a, "),
            ("+-,", "+,", "-."),
            ("@-@,^^,^", "@^", "a,"),
            ("^a", "", "aZ9"),
            ("", "", "aZ9"),
        ] {
            let re = Regex::new(&word_class(isk)).unwrap();
            for c in present.chars().chain(absent.chars()) {
                assert_eq!(
                    re.is_match(&c.to_string()).unwrap(),
                    present.contains(c),
                    "{isk:?}, {c:?}"
                );
            }
        }
    }

    #[test]
    fn optional_classes_apply_defaults_before_exclusions() {
        let classes = ClassInputs {
            keyword: Some(("^-".into(), true)),
            identifier: Some("48-57".into()),
            filename: Some("^162-255,_".into()),
            printable: Some("^1-255,9".into()),
        }
        .compile();
        for (class, included, excluded) in [
            (&classes.keyword, "", "-"),
            (classes.identifier.as_ref().unwrap(), "37", "A-"),
            (classes.filename.as_ref().unwrap(), "_\u{a1}", "Aé"),
            (classes.printable.as_ref().unwrap(), " 0A~\t", "é\x7f"),
        ] {
            let re = Regex::new(class).unwrap();
            for ch in included.chars().chain(excluded.chars()) {
                assert_eq!(re.is_match(&ch.to_string()).unwrap(), included.contains(ch));
            }
        }
    }

    #[test]
    fn word_class_compiles_in_fancy() {
        for isk in [
            "@,48-57,_,192-255",
            "@,48-57,_,192-255,#,:",
            "33,35-39,42-43,45-48,60-62,64-90,94,95,97-122,124,126",
            "",
        ] {
            let c = word_class(isk);
            let pat = format!("(?<!{c})(?={c})foo(?<={c})(?!{c})");
            assert!(
                Regex::new(&pat).is_ok(),
                "class {c:?} from {isk:?} failed to compile"
            );
        }
    }
}
