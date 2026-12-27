//! The classic matching engine: get_delim, get_matching, get_surrounding.
//! Port of vim-matchup's autoload/matchup/delim.vim, replacing vim's
//! cursor-moving searchpos/searchpairpos loops with direct scans over
//! buffer text shared across operations on the same revision.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;

use fancy_regex::{Regex, RegexInput};
use nvim_oxi::api::{Buffer, Window as NvimWindow};

use crate::skip::{skip_at, MidSkip, SkipKind};
use crate::state::{
    ensure_buf, BufCompiled, GOpts, PrefixChecks, SharedRegex, State, TsWords, Union,
};
use crate::types::*;
use crate::vimregex::{fill_backrefs_vim, Opts};
use crate::words::{process_hlend, remove_capture_groups, Side, SideQuery};

pub use crate::lines::Lines;

fn bound_up(line: &str, mut p: usize) -> usize {
    while p < line.len() && !line.is_char_boundary(p) {
        p += 1;
    }
    p
}

/// Next scan resume position after a match starting at `s` (advances one
/// character, allowing overlapping matches like vim with `cpo-=c`).
fn next_pos(line: &str, s: usize) -> Option<usize> {
    let p = bound_up(line, s + 1);
    if p <= line.len() && p > s {
        Some(p)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Operation context
// ---------------------------------------------------------------------------

pub struct Ctx<'a> {
    pub state: &'a State,
    patterns: OnceCell<Rc<BufCompiled>>,
    // An expression can call into the plugin again with its own time budget.
    deadline: Cell<Option<Instant>>,
    stale: Cell<bool>,
    pub buf: Buffer,
    pub win: NvimWindow,
    pub gopts: &'a GOpts,
    pub lines: Rc<Lines>,
    pub mode: String,
    pub synmaxcol: i64,
    /// Actual syntax items in the current window, including manual :syntax
    /// definitions even when the global syntax loader is disabled.
    pub syntax_on: bool,
    // Only enclosing searches revisit candidates across multiple scans.
    // Syntax state can change independently of changedtick between calls.
    syntax_skips: OnceCell<RefCell<HashMap<Pos, bool>>>,
    tree: OnceCell<Option<Rc<crate::treesitter::BufTree>>>,
}

impl<'a> Ctx<'a> {
    pub fn new(
        state: &'a State,
        buf: Buffer,
        win: NvimWindow,
        gopts: &'a GOpts,
        lines: Rc<Lines>,
    ) -> Ctx<'a> {
        let mode: String = crate::nvimrs::get_mode_full().unwrap_or_else(|| "n".to_string());
        let synmaxcol: i64 =
            crate::nvimrs::get_option_as("synmaxcol", buf.handle(), 0).unwrap_or(0);
        let syntax_on = crate::nvimrs::has_syntax();
        Ctx {
            state,
            patterns: OnceCell::new(),
            deadline: Cell::new(None),
            stale: Cell::new(false),
            buf,
            win,
            gopts,
            lines,
            mode,
            synmaxcol,
            syntax_on,
            syntax_skips: OnceCell::new(),
            tree: OnceCell::new(),
        }
    }

    pub fn timeout_start(&self, ms: f64) {
        let deadline = if ms == 0.0 {
            None
        } else {
            std::time::Duration::try_from_secs_f64(ms.max(0.0) / 1000.0)
                .ok()
                .and_then(|budget| Instant::now().checked_add(budget))
        };
        self.deadline.set(deadline);
    }

    /// User expressions can edit the buffer or switch windows. Invalidate
    /// the whole operation, including candidates already found in this block.
    pub(crate) fn revalidate(&self) {
        if self.buf.get_changedtick().ok() != Some(self.lines.tick)
            || nvim_oxi::api::get_current_buf().handle() != self.buf.handle()
            || nvim_oxi::api::get_current_win().handle() != self.win.handle()
        {
            self.stale.set(true);
        }
    }

    pub(crate) fn stale(&self) -> bool {
        self.stale.get()
    }

    /// An absolute deadline avoids two clock reads and rounding drift per hit.
    pub fn cancelled(&self) -> bool {
        self.stale()
            || self
                .deadline
                .get()
                .is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// Resolve the engine once per operation, including the result of
    /// parsing. The presence of a parser alone does not guarantee a tree.
    pub(crate) fn tree(&self) -> Option<&crate::treesitter::BufTree> {
        self.tree
            .get_or_init(|| {
                let lang = crate::treesitter::active_lang(
                    self.state,
                    self.gopts,
                    &self.buf,
                    self.lines.total,
                )?;
                crate::treesitter::ensure_tree(self.state, &self.lines, &lang)
            })
            .as_deref()
    }

    /// A successful Tree-sitter current lookup needs no classic patterns.
    /// On a failed parse keep the full match_words even on the first call.
    pub(crate) fn compiled(&self) -> &BufCompiled {
        self.patterns.get_or_init(|| {
            let words = match self.tree() {
                None => TsWords::None,
                Some(_) if self.gopts.ts_include_match_words => TsWords::Filter,
                Some(_) => TsWords::NoWords,
            };
            ensure_buf(self, words)
        })
    }

    pub fn cursor(&self) -> Option<Pos> {
        // nvim_win_get_cursor: line is 1-based, col is 0-based
        let (r, c) = self.win.get_cursor().ok()?;
        Some(Pos::new(r, c + 1))
    }

    fn skip_at(&self, line: &str, lnum: usize, cnum: usize) -> bool {
        let evaluate = || {
            let kind = &self.compiled().skip;
            let skip = skip_at(self.state, kind, line, lnum, cnum, self.syntax_on);
            if matches!(kind, SkipKind::Raw { .. }) {
                self.revalidate();
            }
            skip
        };
        let Some(cache) = self.syntax_skips.get() else {
            return evaluate();
        };
        let pos = Pos::new(lnum, cnum);
        if let Some(&skip) = cache.borrow().get(&pos) {
            return skip;
        }
        let skip = evaluate();
        let mut cache = cache.borrow_mut();
        if cache.len() < SYNTAX_CACHE_SIZE {
            cache.insert(pos, skip);
        }
        skip
    }

    pub fn mode_char(&self) -> char {
        self.mode.chars().next().unwrap_or('n')
    }

    fn translate_opts(&self, captures: bool) -> Opts {
        Opts {
            word: self.compiled().word.clone(),
            ignorecase: self.compiled().ignorecase,
            captures,
            scan: false,
        }
    }

    /// Compile a (possibly dynamically filled) vim pattern for scanning.
    fn compile_pat(&self, vim: &str) -> Option<CPat> {
        let (re, checks, main) = self
            .state
            .compile_checked(vim, &self.translate_opts(false))?;
        let fast_main = {
            let mut o = self.translate_opts(false);
            o.scan = true;
            // no per-call compile validation: an invalid part makes the
            // combined compile_fast fail and the scan falls back to fancy
            self.state.translate_cached(vim, &o).map(|t| t.pattern)
        };
        Some(CPat {
            main,
            re,
            checks,
            fast_main,
        })
    }
}

#[derive(Clone)]
pub struct CPat {
    pub main: String,
    pub re: SharedRegex,
    pub checks: PrefixChecks,
    /// Lookaround-free DFA pattern for scan loops (over-approximates
    /// positions; side_at verifies exactly). None when untranslatable.
    pub fast_main: Option<String>,
}

/// Scan-loop regex: the DFA variant when available, fancy otherwise.
#[derive(Clone, Copy)]
enum Scanner<F, E> {
    Fast(F),
    Fancy(E),
}

type ScanRe<'a> = Scanner<&'a regex::Regex, &'a Regex>;

impl<'a> ScanRe<'a> {
    fn hits(
        self,
        lnum: usize,
        line: &'a str,
        from: usize,
        through: usize,
    ) -> impl Iterator<Item = Hit> + 'a {
        let mut pos = Some(bound_up(line, from));
        std::iter::from_fn(move || {
            let start = pos.take()?;
            if start > through || start > line.len() {
                return None;
            }
            let (start0, end0) = self.find_at(line, start)?;
            if start0 > through {
                return None;
            }
            pos = next_pos(line, start0);
            Some(Hit { lnum, start0, end0 })
        })
    }

    fn find_at(&self, line: &str, pos: usize) -> Option<(usize, usize)> {
        match self {
            ScanRe::Fast(r) => r.find_at(line, pos).map(|m| (m.start(), m.end())),
            ScanRe::Fancy(r) => r
                .find_from_pos(line, pos)
                .ok()
                .flatten()
                .map(|m| (m.start(), m.end())),
        }
    }
}

/// Search inclusive ranges of start bytes, nearest first. Each scanner still
/// sees the complete line (overlap, lookaround and anchors must cross batch
/// boundaries). Grow on sparse input, reusing a small buffer on dense input.
fn reverse_find<T, I: Iterator<Item = Hit>>(
    ctx: &Ctx,
    reversed: &mut Vec<Hit>,
    from: usize,
    mut through: usize,
    hits: impl Fn(usize, usize) -> I,
    mut visit: impl FnMut(Hit) -> Option<T>,
) -> Option<T> {
    let mut span = 16usize;
    while through >= from {
        if ctx.cancelled() {
            return None;
        }
        let start = through.saturating_sub(span - 1).max(from);
        reversed.clear();
        for h in hits(start, through) {
            if ctx.cancelled() {
                return None;
            }
            reversed.push(h);
        }
        for &h in reversed.iter().rev() {
            if ctx.cancelled() {
                return None;
            }
            if let Some(result) = visit(h) {
                return Some(result);
            }
        }
        if start == from {
            break;
        }
        if reversed.len() < 16 {
            span = span.saturating_mul(4);
        }
        through = start - 1;
    }
    None
}

fn anchored(line: &str, start0: usize) -> RegexInput<'_, str> {
    RegexInput::new(line).from_pos(start0).anchored(true)
}

fn checks_ok(checks: &[(SharedRegex, bool)], line: &str, start0: usize) -> bool {
    if checks.is_empty() {
        return true;
    }
    let prefix = &line[..start0.min(line.len())];
    checks.iter().all(|(re, neg)| {
        let m = re.is_match(prefix).unwrap_or(false);
        if *neg {
            !m
        } else {
            m
        }
    })
}

// ---------------------------------------------------------------------------
// get_delim
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Direction {
    Next,
    Prev,
    Current,
}

#[derive(Clone)]
pub struct GetDelimOpts {
    pub direction: Direction,
    pub side: SideQuery,
    pub insertmode: bool,
    pub check_skip: Option<bool>,
    pub stopline: usize,
    pub highlighting: bool,
    pub at: Option<Pos>,
}

impl GetDelimOpts {
    pub fn new(direction: Direction, side: SideQuery) -> GetDelimOpts {
        GetDelimOpts {
            direction,
            side,
            insertmode: false,
            check_skip: None,
            stopline: 0, // 0 = use gopts.delim_stopline
            highlighting: false,
            at: None,
        }
    }

    /// Insert mode points between characters. Test the preceding byte,
    /// including the last byte of a multibyte delimiter. Visual mode can
    /// place the cursor one byte past the end of the line.
    pub(crate) fn cursor_byte(&self, ctx: &Ctx, cur: Pos) -> Option<usize> {
        let mut col = cur.cnum.saturating_sub(1);
        if self.direction != Direction::Current {
            return Some(col);
        }
        if self.insertmode {
            col = col.checked_sub(1)?;
        }
        if is_visual_mode(&ctx.mode) && col >= ctx.lines.get1(cur.lnum)?.len() {
            col = col.saturating_sub(1);
        }
        Some(col)
    }
}

#[derive(Clone, Copy, Debug)]
struct Hit {
    lnum: usize,
    start0: usize,
    end0: usize,
}

impl Hit {
    fn cnum(&self) -> usize {
        self.start0 + 1
    }
}

/// True when the byte at 0-based column `c0` is not punctuation
/// (vim's `getline(lnum)[cnum-1] =~? '[^[:punct:]]'`).
fn char_not_punct(line: &str, c0: usize) -> bool {
    match line.as_bytes().get(c0) {
        None => false,
        Some(&b) if b < 0x80 => !(b as char).is_ascii_punctuation(),
        Some(_) => true,
    }
}

/// Visual modes per vim's `stridx("vV\<c-v>", mode()) > -1`; nvim reports
/// visual-block as either "\x16" or "^V".
fn is_visual_mode(mode: &str) -> bool {
    mode.starts_with('v')
        || mode.starts_with('V')
        || mode.contains('\x16')
        || mode.starts_with("^V")
}

/// Port of s:get_delim (delim.vim:324).
pub fn get_delim(ctx: &Ctx, opts: &GetDelimOpts) -> Option<Delim> {
    classic_delim(ctx, opts, None)
}

fn classic_delim(ctx: &Ctx, opts: &GetDelimOpts, nearest: Option<Pos>) -> Option<Delim> {
    if ctx.compiled().sets.is_empty() || ctx.stale() {
        return None;
    }
    // async events pending (delim.vim:363)
    if crate::nvimrs::state_busy() {
        return None;
    }
    let timer = ctx.state.perf.tic("s:get_delim");

    let union = ctx.compiled().unions.get(&opts.side)?;
    if union.empty {
        return None;
    }

    let cur = match opts.at {
        Some(p) => p,
        None => ctx.cursor()?,
    };
    if cur.lnum == 0 || cur.lnum > ctx.lines.total {
        return None;
    }
    let cur0 = opts.cursor_byte(ctx, cur)?;
    let cursorpos = cur0 + 1;

    let stopline = if opts.stopline > 0 {
        opts.stopline
    } else {
        ctx.gopts.delim_stopline
    };

    // A classic candidate beyond the nearest Tree-sitter hit cannot win.
    let stopline = nearest.map_or(stopline, |p| stopline.min(cur.lnum.abs_diff(p.lnum)));

    // check_skip determination (delim.vim:387-400)
    let line = ctx.lines.get1(cur.lnum)?;
    let cursor_skip = || ctx.skip_at(line, cur.lnum, cursorpos.min(line.len().max(1)));
    let noskips = ctx.gopts.delim_noskips;
    let check_skip = opts.check_skip.unwrap_or_else(|| match opts.direction {
        Direction::Current => noskips >= 2 || (noskips >= 1 && char_not_punct(line, cur0)),
        _ => noskips >= 2 || !cursor_skip(),
    });
    if opts.direction == Direction::Current && check_skip && cursor_skip() {
        return None;
    }

    timer.toc("setup");

    // Keep the complete line available to anchors, lookaround and overlapping
    // matches. Only the start position is bounded by the cursor.
    let found = match opts.direction {
        Direction::Current => {
            if let Some(bytes) = &union.punctuation {
                let b = *line.as_bytes().get(cur0)?;
                if !bytes.contains(b) {
                    return None;
                }
                let h = Hit {
                    lnum: cur.lnum,
                    start0: cur0,
                    end0: cur0 + 1,
                };
                match classify(ctx, line, h, opts, cur0) {
                    Classify::Claimed(d) => Some((h, d)),
                    _ => None,
                }
            } else {
                let re = ScanRe::Fancy(union.re.as_ref()?);
                let from = union
                    .max_bytes
                    .map_or(0, |width| cursorpos.saturating_sub(width));
                reverse_find(
                    ctx,
                    &mut Vec::new(),
                    from,
                    cur0.min(line.len()),
                    |a, b| re.hits(cur.lnum, line, a, b),
                    |h| {
                        if h.end0 <= cur0 {
                            return None;
                        }
                        match classify(ctx, line, h, opts, cur0) {
                            Classify::Claimed(d) => Some(Some((h, d))),
                            Classify::Rejected => Some(None),
                            Classify::Unclaimed => None,
                        }
                    },
                )?
            }
        }
        Direction::Next | Direction::Prev => find_near(ctx, opts, union, cur, stopline, check_skip),
    };

    timer.toc("first_pass");

    let (hit, delim) = found?;
    if ctx.cancelled() {
        return None;
    }
    let line = ctx.lines.get1(hit.lnum)?;

    // skip state recorded on the delim (delim.vim:486-496)
    let mut skip_state = false;
    if !check_skip && (ctx.synmaxcol == 0 || hit.cnum() as i64 <= ctx.synmaxcol) {
        skip_state = ctx.skip_at(line, hit.lnum, hit.cnum());
    }

    timer.toc("got_results");
    if ctx.stale() {
        return None;
    }
    Some(Delim {
        skip: skip_state,
        ..delim
    })
}

/// Port of s:get_delim_multi (delim.vim:43): merge the treesitter and
/// classic engine results. Current: treesitter wins when non-empty (the
/// original returns the first non-empty engine result, treesitter first);
/// next/prev: the position closest to the cursor in the scan direction.
pub fn get_delim_multi(ctx: &Ctx, opts: &GetDelimOpts) -> Option<Delim> {
    if ctx.cancelled() {
        return None;
    }
    let ts = crate::treesitter::get_delim(ctx, opts);
    match opts.direction {
        Direction::Current => ts.or_else(|| get_delim(ctx, opts)),
        direction => {
            let nearest = ts.as_ref().map(Delim::pos);
            if nearest.is_some() && nearest == opts.at.or_else(|| ctx.cursor()) {
                return ts;
            }
            let classic = classic_delim(ctx, opts, nearest);
            if ctx.cancelled() {
                return None;
            }
            match (ts, classic) {
                (Some(t), Some(c)) => {
                    let tv = t.pos();
                    let cv = c.pos();
                    let take_ts = if direction == Direction::Next {
                        tv <= cv
                    } else {
                        tv >= cv
                    };
                    Some(if take_ts { t } else { c })
                }
                (t, c) => t.or(c),
            }
        }
    }
}

/// Skip-based rejection during next/prev scans (delim.vim:443-457).
fn reject_by_skip(ctx: &Ctx, h: Hit, line: &str, check_skip: bool, forward: bool) -> bool {
    let noskips = ctx.gopts.delim_noskips;
    let should_check =
        check_skip || (noskips == 1 && char_not_punct(line, h.start0)) || noskips >= 2;
    if !should_check {
        return false;
    }
    if !ctx.skip_at(line, h.lnum, h.cnum()) {
        return false;
    }
    // at buffer edges, accept anyway (delim.vim:448-449)
    let at_edge = if forward {
        h.lnum >= ctx.lines.total
            && h.cnum()
                >= ctx
                    .lines
                    .get1(ctx.lines.total)
                    .map(|l| l.len())
                    .unwrap_or(0)
    } else {
        h.lnum <= 1 && h.cnum() <= 1
    };
    !at_edge
}

/// Port of s:parser_delim_new (delim.vim:527): identify which (set, side,
/// word) matches at the hit and extract capture groups.
/// Result of classifying a first-pass hit.
enum Classify {
    /// A word claimed the position and the delim was built.
    Claimed(Delim),
    /// A word's anchored pattern matched (obligations pass) but a
    /// parser-level check failed (syn requirement, \ze extent): vim's
    /// parser returns {} here, so get_delim fails without retrying.
    Rejected,
    /// No word claimed the position: a false positive of the
    /// obligation-free union regex; vim's searchpos would have kept
    /// scanning, so the caller continues.
    Unclaimed,
}

fn classify(ctx: &Ctx, line: &str, hit: Hit, opts: &GetDelimOpts, cur0: usize) -> Classify {
    let bc = ctx.compiled();
    let dispatch = match bc.dispatch.get(&opts.side) {
        Some(d) => d,
        None => return Classify::Unclaimed,
    };
    // candidates whose pattern can start with this byte; hits at EOL
    // (empty matches) fall back to all words
    let candidates: &[crate::state::WordRef] = match line.as_bytes().get(hit.start0) {
        Some(b) => &dispatch.by_byte[*b as usize],
        None => &dispatch.all,
    };
    let prefix = &line[..hit.start0.min(line.len())];
    let mut any_claimed = false;
    for wref in candidates {
        let si = wref.set;
        let side = wref.side;
        let mid_id = wref.mid_id;
        let cset = &bc.sets[si];
        let lset = &bc.lists.sets[si];
        let cw = match cset.word(side, mid_id) {
            Some(w) => w,
            None => continue,
        };
        let Some((re, checks)) = cw.classifier(opts.highlighting) else {
            continue;
        };
        let use_hlend = cw.has_hlend && opts.highlighting;

        // cheap obligation pre-filter: a positive prefix check cannot match
        // a line prefix that lacks its leading literal
        let lits = if use_hlend {
            &cw.hlend_req_lits
        } else {
            &cw.req_lits
        };
        if !lits.iter().all(|l| prefix.contains(l.as_str())) {
            continue;
        }
        // ASCII comparisons cannot rule out a Unicode case-folded match.
        if let Some((pref, ic)) = &cw.lit_prefix {
            let suffix = &line.as_bytes()[hit.start0..];
            let seg = &suffix[..pref.len().min(suffix.len())];
            let mismatch = if *ic {
                pref.is_ascii() && seg.is_ascii() && !seg.eq_ignore_ascii_case(pref.as_bytes())
            } else {
                seg != pref.as_bytes()
            };
            if mismatch {
                continue;
            }
        }

        let caps = match re.captures_input(anchored(line, hit.start0)) {
            Ok(Some(c)) => c,
            _ => continue,
        };
        let m0 = match caps.get(0) {
            Some(m) => m,
            None => continue,
        };
        if m0.start() != hit.start0 {
            continue;
        }
        if !checks_ok(checks, line, hit.start0) {
            continue;
        }
        // a word's anchored pattern matches here: this is a position
        // vim's searchpos would have stopped at
        any_claimed = true;
        // for current, reject matches the cursor is outside of
        // (matters for \ze; delim.vim:583-586)
        if !use_hlend && opts.direction == Direction::Current && m0.end() <= cur0 {
            continue;
        }
        // \g{syn;...} requirement (delim.vim:594-607)
        if cw
            .syntax
            .as_ref()
            .is_some_and(|syn| !syn.accepts(hit.lnum, hit.cnum()))
        {
            continue;
        }

        // build the delim
        let match_text = line[m0.start()..m0.end()].to_string();
        let two = &lset.regextwo;
        let word_id = match side {
            Side::Open => 0,
            Side::Mid => mid_id,
            Side::Close => two.mid_list.len() + 1,
        };
        let mut groups: HashMap<u32, String> = HashMap::new();
        let mut augment_str = String::new();
        let mut augment_unresolved = Default::default();
        if side == Side::Open {
            for &br in &two.need_grp {
                if let Some(gm) = caps.get(br as usize) {
                    if !gm.as_str().is_empty() {
                        groups.insert(br, gm.as_str().to_string());
                    }
                }
            }
        } else {
            if let Some(renu) = two.grp_renu.get(&word_id) {
                for (&br, &to) in renu {
                    let txt = caps.get(br as usize).map(|m| m.as_str()).unwrap_or("");
                    groups.insert(to, txt.to_string());
                }
            }
            if let Some(aug) = two.aug_comp.get(&word_id).and_then(|v| v.first()) {
                augment_str = fill_backrefs_vim(&aug.str, &groups);
                augment_unresolved = aug.outputmap.clone();
            }
        }

        return Classify::Claimed(Delim {
            lnum: hit.lnum,
            cnum: hit.cnum(),
            match_: match_text,
            side,
            set: si,
            word_id,
            skip: false,
            groups,
            augment_str,
            augment_unresolved,
            highlighting: opts.highlighting,
            match_index: 0,
            ts: None,
        });
    }
    if any_claimed {
        Classify::Rejected
    } else {
        Classify::Unclaimed
    }
}

// ---------------------------------------------------------------------------
// get_matching
// ---------------------------------------------------------------------------

fn sentinel() -> Vec<(String, usize, usize)> {
    vec![(String::new(), 0, 0)]
}

/// The exact patterns and their cheaper union have the same lifetime. Fixed
/// patterns are prepared on first use per set. Substituted backreferences
/// depend on the seed and must stay local to that search.
pub(crate) struct ScanPlan {
    words: Vec<CPat>,
    scanner: Scanner<Rc<regex::Regex>, SharedRegex>,
}

impl ScanPlan {
    fn new(ctx: &Ctx, words: Vec<CPat>) -> Option<Self> {
        let union = |parts: Vec<&str>| format!("(?:{})", parts.join(")|(?:"));
        let fast = words
            .iter()
            .map(|p| p.fast_main.as_deref())
            .collect::<Option<Vec<_>>>()
            .and_then(|parts| ctx.state.compile_fast(&union(parts)));
        let scanner = if let Some(re) = fast {
            Scanner::Fast(re)
        } else {
            let parts = words.iter().map(|p| p.main.as_str()).collect();
            Scanner::Fancy(ctx.state.compile_fancy(&union(parts))?)
        };
        Some(Self { words, scanner })
    }

    fn scan_re(&self) -> ScanRe<'_> {
        match &self.scanner {
            Scanner::Fast(re) => ScanRe::Fast(re),
            Scanner::Fancy(re) => ScanRe::Fancy(re),
        }
    }

    /// Validate a union hit at the exact byte offset, retaining the whole
    /// line as context for anchors and lookaround. Return side and true end.
    fn side_at(&self, line: &str, start0: usize) -> Option<(usize, usize)> {
        for (i, word) in self.words.iter().enumerate() {
            if let Ok(Some(m)) = word.re.find_input(anchored(line, start0)) {
                if m.start() == start0 && checks_ok(&word.checks, line, start0) {
                    return Some((i, m.end()));
                }
            }
        }
        None
    }
}

/// Port of s:get_matching_delims (delim.vim:681). `delim` is mutated:
/// groups are enriched from the counterpart match (as vim mutates the
/// delim dict), which the mid -> up -> down flow depends on.
pub fn get_matching_raw(
    ctx: &Ctx,
    delim: &mut Delim,
    down: bool,
    stopline: usize,
) -> Vec<(String, usize, usize)> {
    let timer = ctx.state.perf.tic("get_matching_delims");

    let lset = match ctx.compiled().lists.sets.get(delim.set) {
        Some(s) => s,
        None => return sentinel(),
    };
    let cset = &ctx.compiled().sets[delim.set];

    let seed = delim.pos();
    let mid_skip = compute_mid_skip(ctx, delim);
    let invert = delim.skip;
    let skip = |lnum: usize, cnum: usize, line: &str| -> bool {
        let base = || ctx.skip_at(line, lnum, cnum) != invert;
        match mid_skip {
            Some(ms) => ms.eval(line, lnum, cnum, base),
            None => base(),
        }
    };
    if let Some(pair) = cset.punctuation {
        let check_skip = mid_skip.is_some()
            || ctx.syntax_on
            || match ctx.compiled().skip {
                SkipKind::Default => invert,
                SkipKind::Syn { empty, .. } => empty != invert,
                _ => true,
            };
        let hit = scan_punctuation(ctx, seed, down, stopline, pair, &|l, c, text| {
            check_skip && skip(l, c, text)
        });
        timer.toc("initial_pair");
        return hit.map(|h| vec![h]).unwrap_or_else(sentinel);
    }

    let fixed = lset.regextwo.need_grp.is_empty()
        && delim.augment_str.is_empty()
        && delim.augment_unresolved.is_empty();
    let prepare_pair = || {
        // Pattern selection (delim.vim:690-717).
        let (mut open, mut close) = (&lset.regexone.open, &lset.regexone.close);
        if !down && !delim.augment_str.is_empty() {
            open = &delim.augment_str;
        }
        if down && delim.side == Side::Mid && !delim.augment_unresolved.is_empty() {
            open = &lset.regextwo.open;
            close = &lset.regextwo.close;
        }
        let open = fill_backrefs_vim(&remove_capture_groups(open), &delim.groups);
        let close = fill_backrefs_vim(&remove_capture_groups(close), &delim.groups);
        let mut words = vec![ctx.compile_pat(&open)?];
        if open != close {
            words.push(ctx.compile_pat(&close)?);
        }
        ScanPlan::new(ctx, words)
    };
    let dynamic;
    let plan = if fixed {
        cset.pair_plan.get_or_init(prepare_pair)
    } else {
        dynamic = prepare_pair();
        &dynamic
    };
    let Some(plan) = plan else { return sentinel() };
    let same = plan.words.len() == 1;
    let mut depth = 0usize;
    let corr = scan(ctx, plan.scan_re(), seed, down, stopline, |h, line| {
        let Some((side, _)) = plan.side_at(line, h.start0) else {
            return false;
        };
        if same {
            // Identical sides have no nesting or skip evaluation, but still
            // require exact word boundaries and prefix obligations.
            return true;
        }
        if skip(h.lnum, h.cnum(), line) {
            return false;
        }
        if (side == 0) == down {
            depth += 1;
        } else if depth == 0 {
            return true;
        } else {
            depth -= 1;
        }
        false
    });

    timer.toc("initial_pair");

    let corr = match corr {
        Some(h) => h,
        None => return sentinel(),
    };

    // ---- re-match the counterpart for text + groups (delim.vim:778-807)
    let word = if down { &cset.close } else { &cset.open };
    let Some((re, checks)) = word.classifier(delim.highlighting) else {
        return sentinel();
    };
    let Some(line) = ctx.lines.get1(corr.lnum) else {
        return sentinel();
    };
    let mut match_corr = line.get(corr.start0..corr.end0).unwrap_or_default();
    if let Ok(Some(caps)) = re.captures_input(anchored(line, corr.start0)) {
        if let Some(m) = caps
            .get(0)
            .filter(|m| m.start() == corr.start0 && checks_ok(checks, line, corr.start0))
        {
            match_corr = m.as_str();
            let mut capture = |from: u32, to| {
                if let Some(group) = caps.get(from as usize).filter(|g| !g.as_str().is_empty()) {
                    delim
                        .groups
                        .entry(to)
                        .or_insert_with(|| group.as_str().to_owned());
                }
            };
            if down {
                let id = lset.regextwo.mid_list.len() + 1;
                if let Some(renu) = lset.regextwo.grp_renu.get(&id) {
                    for (&from, &to) in renu {
                        capture(from, to);
                    }
                }
            } else {
                for &to in &lset.regextwo.need_grp {
                    capture(to, to);
                }
            }
        }
    }

    timer.toc("get_matches");

    // ---- phase 2: collect mids between seed and counterpart
    // (delim.vim:811-864)
    let mut list: Vec<(String, usize, usize)> = Vec::new();
    let mids_vim = &lset.regexone.mid;
    if !mids_vim.is_empty() && !ctx.gopts.delim_nomids && !same {
        let hlend = lset.regextwo.extra_info.mid_hlend && delim.highlighting;
        let prepare_mids = || {
            let mut mid = fill_backrefs_vim(&remove_capture_groups(mids_vim), &delim.groups);
            if hlend {
                mid = process_hlend(&mid, -1);
            }
            let words = vec![
                plan.words[0].clone(),
                ctx.compile_pat(&mid)?,
                plan.words[1].clone(),
            ];
            ScanPlan::new(ctx, words)
        };
        let dynamic;
        let mid_plan = if fixed {
            cset.mid_plans[usize::from(hlend)].get_or_init(prepare_mids)
        } else {
            dynamic = prepare_mids();
            &dynamic
        };
        if let Some(mids) = mid_plan {
            let mut depth = 0usize;
            let distance = seed.lnum.abs_diff(corr.lnum);
            scan(ctx, mids.scan_re(), seed, down, distance, |h, line| {
                if h.lnum == corr.lnum
                    && if down {
                        h.start0 >= corr.start0
                    } else {
                        h.start0 <= corr.start0
                    }
                {
                    return true;
                }
                let Some((side, end)) = mids.side_at(line, h.start0) else {
                    return false;
                };
                if skip(h.lnum, h.cnum(), line) {
                    return false;
                }
                match if down { side } else { 2 - side } {
                    0 => depth += 1,
                    1 if depth == 0 => {
                        list.push((line[h.start0..end].to_owned(), h.lnum, h.cnum()))
                    }
                    2 => depth = depth.saturating_sub(1),
                    _ => {}
                }
                false
            });
            if ctx.cancelled() {
                return sentinel();
            }
        }
    }

    list.push((match_corr.to_owned(), corr.lnum, corr.cnum()));
    if !down {
        list.reverse();
    }

    timer.toc("mids");
    list
}

/// Scan exact punctuation pairs directly. Skip expressions still see the
/// original one-based positions in search order, including in reverse.
fn scan_punctuation(
    ctx: &Ctx,
    seed: Pos,
    down: bool,
    stopline: usize,
    (open, close): (u8, u8),
    skip: &impl Fn(usize, usize, &str) -> bool,
) -> Option<(String, usize, usize)> {
    let mut depth = 0usize;
    for lnum in scan_rows(ctx, seed, down, stopline) {
        if ctx.cancelled() {
            return None;
        }
        let line = ctx.lines.get1(lnum)?;
        let start = if down && lnum == seed.lnum {
            seed.cnum.min(line.len())
        } else {
            0
        };
        let end = if !down && lnum == seed.lnum {
            seed.cnum.saturating_sub(1).min(line.len())
        } else {
            line.len()
        };
        let mut hits = memchr::memchr2_iter(open, close, &line.as_bytes()[start..end]);
        while let Some(offset) = if down { hits.next() } else { hits.next_back() } {
            let i = offset + start;
            if ctx.cancelled() {
                return None;
            }
            if skip(lnum, i + 1, line) {
                continue;
            }
            if (line.as_bytes()[i] == open) == down {
                depth += 1;
            } else if depth == 0 {
                return Some((line[i..i + 1].to_owned(), lnum, i + 1));
            } else {
                depth -= 1;
            }
        }
    }
    None
}

fn scan_rows(ctx: &Ctx, seed: Pos, down: bool, stopline: usize) -> impl Iterator<Item = usize> {
    let limit = if down {
        ctx.lines.total.saturating_sub(seed.lnum)
    } else {
        seed.lnum.saturating_sub(1)
    };
    (0..=stopline.min(limit)).map(move |i| if down { seed.lnum + i } else { seed.lnum - i })
}

/// Visit overlapping hits strictly after/before the seed. Reverse scans use
/// the same forward regex and reverse only the eligible hits, reusing storage
/// across lines. Returning true from visit selects the hit and stops the walk.
fn scan(
    ctx: &Ctx,
    re: ScanRe,
    seed: Pos,
    down: bool,
    stopline: usize,
    mut visit: impl FnMut(Hit, &str) -> bool,
) -> Option<Hit> {
    let mut reversed = Vec::new();
    for lnum in scan_rows(ctx, seed, down, stopline) {
        if ctx.cancelled() {
            return None;
        }
        let line = ctx.lines.get1(lnum)?;
        let from = if down && lnum == seed.lnum {
            seed.cnum
        } else {
            0
        };
        let through = if !down && lnum == seed.lnum {
            let Some(last) = seed.cnum.checked_sub(2) else {
                continue;
            };
            last
        } else {
            line.len()
        };
        if down {
            for hit in re.hits(lnum, line, from, through) {
                if ctx.cancelled() {
                    return None;
                }
                if visit(hit, line) {
                    return Some(hit);
                }
            }
        } else if let Some(hit) = reverse_find(
            ctx,
            &mut reversed,
            from,
            through.min(line.len()),
            |a, b| re.hits(lnum, line, a, b),
            |hit| visit(hit, line).then_some(hit),
        ) {
            return Some(hit);
        }
    }
    None
}

/// Merge the sorted DFA and exotic hits lazily, classifying a shared start
/// just once. An accepted forward hit can stop both scanners immediately.
fn union_hits<'a>(
    union: &'a Union,
    lnum: usize,
    line: &'a str,
    from: usize,
    through: usize,
) -> impl Iterator<Item = Hit> + 'a {
    let mut fast = union
        .fast
        .iter()
        .flat_map(move |re| ScanRe::Fast(re).hits(lnum, line, from, through))
        .peekable();
    let mut exotic = union
        .exotic
        .iter()
        .flat_map(move |re| ScanRe::Fancy(re).hits(lnum, line, from, through))
        .peekable();
    std::iter::from_fn(move || match (fast.peek(), exotic.peek()) {
        (None, _) => exotic.next(),
        (_, None) => fast.next(),
        (Some(a), Some(b)) if a.start0 < b.start0 => fast.next(),
        (Some(a), Some(b)) if a.start0 > b.start0 => exotic.next(),
        _ => {
            exotic.next();
            fast.next()
        }
    })
}

fn find_near(
    ctx: &Ctx,
    opts: &GetDelimOpts,
    union: &Union,
    cur: Pos,
    stopline: usize,
    check_skip: bool,
) -> Option<(Hit, Delim)> {
    let forward = opts.direction == Direction::Next;
    let mut reversed = Vec::new();
    let raw0 = cur.cnum.saturating_sub(1);
    let count = if forward {
        ctx.lines.total - cur.lnum
    } else {
        cur.lnum - 1
    };
    for delta in 0..=stopline.min(count) {
        if ctx.cancelled() {
            return None;
        }
        let lnum = if forward {
            cur.lnum + delta
        } else {
            cur.lnum - delta
        };
        let line = ctx.lines.get1(lnum)?;
        let from = if forward && delta == 0 { raw0 } else { 0 };
        let through = if !forward && delta == 0 {
            raw0.min(line.len())
        } else {
            line.len()
        };

        // Only positions a word actually claims are eligible for the skip
        // check. A parser-level rejection at an unskipped position ends the
        // search, whereas a false positive from the DFA does not.
        let accept = |h: Hit| -> Option<Option<(Hit, Delim)>> {
            if ctx.cancelled() {
                return Some(None);
            }
            let candidate = classify(ctx, line, h, opts, raw0);
            if matches!(candidate, Classify::Unclaimed)
                || reject_by_skip(ctx, h, line, check_skip, forward)
            {
                return None;
            }
            Some(match candidate {
                Classify::Claimed(d) => Some((h, d)),
                _ => None,
            })
        };
        let result = if let Some(bytes) = &union.punctuation {
            let mut hits = (from..line.len().min(through + 1))
                .filter(|&i| bytes.contains(line.as_bytes()[i]))
                .map(|start0| Hit {
                    lnum,
                    start0,
                    end0: start0 + 1,
                });
            if forward {
                hits.find_map(accept)
            } else {
                hits.rev().find_map(accept)
            }
        } else if forward {
            union_hits(union, lnum, line, from, through).find_map(accept)
        } else {
            reverse_find(
                ctx,
                &mut reversed,
                from,
                through,
                |a, b| union_hits(union, lnum, line, a, b),
                accept,
            )
        };
        if let Some(result) = result {
            return result;
        }
    }
    None
}

fn compute_mid_skip<'a>(ctx: &'a Ctx, delim: &Delim) -> Option<&'a MidSkip> {
    if ctx.compiled().mid_rules.is_empty() {
        return None;
    }
    let syn;
    let text = if delim.side == Side::Mid {
        delim.match_.as_str()
    } else if ctx.syntax_on {
        syn = crate::skip::syn_name(delim.lnum, delim.cnum, false);
        &syn
    } else {
        ""
    };
    for rule in &ctx.compiled().mid_rules {
        let re = if delim.side == Side::Mid {
            &rule.word
        } else {
            &rule.syntax
        };
        if re
            .as_ref()
            .is_some_and(|re| re.is_match(text).unwrap_or(false))
        {
            return rule.skip.as_ref();
        }
    }
    ctx.compiled().mid_default.as_ref()
}

pub struct MatchOpts {
    pub stopline: usize,
    pub highlighting: bool,
}

/// Port of matchup#delim#get_matching (delim.vim:64): builds the full
/// matching list with circular links.
pub fn get_matching(ctx: &Ctx, seed: &Delim, opts: &MatchOpts) -> MatchingList {
    if seed.lnum == 0 {
        return MatchingList::default();
    }
    let stopline = if opts.stopline > 0 {
        opts.stopline
    } else {
        ctx.gopts.delim_stopline
    };

    let mut work = None;
    let mut matches: Vec<Option<(String, usize, usize)>> = Vec::new();
    let downs: &[bool] = match seed.side {
        Side::Open => &[true],
        Side::Close => &[false],
        Side::Mid => &[false, true],
    };
    for &down in downs {
        if !matches.is_empty() {
            matches.push(None);
        }
        let res = if let Some(info) = &seed.ts {
            crate::treesitter::get_matching(ctx, info, down)
        } else {
            get_matching_raw(
                ctx,
                work.get_or_insert_with(|| seed.clone()),
                down,
                stopline,
            )
        };
        if res.is_empty() {
            continue;
        }
        if res[0].1 > 0 {
            matches.extend(res.into_iter().map(Some));
        } else if down {
            matches.clear();
        }
    }
    match seed.side {
        Side::Open => matches.insert(0, None),
        Side::Close => matches.push(None),
        Side::Mid => {}
    }

    let len = matches.len();
    if len == 0 || ctx.cancelled() {
        return MatchingList::default();
    }
    let mut delims: Vec<Delim> = Vec::with_capacity(len);
    let mut seed_index = 0;
    for (i, entry) in matches.into_iter().enumerate() {
        match entry {
            None => {
                seed_index = i;
                let mut d = seed.clone();
                d.match_index = i;
                delims.push(d);
            }
            Some((m, l, c)) => {
                let mut d = seed.clone();
                d.lnum = l;
                d.cnum = c;
                d.match_ = m;
                d.side = if i == 0 {
                    Side::Open
                } else if i == len - 1 {
                    Side::Close
                } else {
                    Side::Mid
                };
                d.word_id = MID_SENTINEL;
                d.match_index = i;
                delims.push(d);
            }
        }
    }

    let virtual_end = len >= 2 && delims[len - 1].match_.is_empty();
    if virtual_end && seed.highlighting && len <= 2 {
        return MatchingList::default();
    }
    MatchingList {
        delims,
        seed: seed_index,
        cycle_len: len - usize::from(virtual_end),
    }
}

// ---------------------------------------------------------------------------
// get_surrounding
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
pub struct SurroundOpts {
    pub local: Option<bool>,
    pub stopline: usize,
    pub check_skip: bool,
    pub highlighting: bool,
}

const SYNTAX_CACHE_SIZE: usize = 8192;
const SYNTAX_BLOCK_LINES: usize = 256;

/// Neovim computes syntax forwards. Alternating backwards by one opener
/// and forwards to its close repeatedly restarts that computation. After
/// crossing several siblings, prime one block of candidate positions in
/// document order. Never speculate on user expressions or cache across ops.
fn prime_syntax(ctx: &Ctx, start: usize, end: usize) {
    let Some(union) = ctx.compiled().unions.get(&SideQuery::BothAll) else {
        return;
    };
    let Some(cache) = ctx.syntax_skips.get() else {
        return;
    };
    let budget = SYNTAX_CACHE_SIZE - cache.borrow().len();
    let opts = GetDelimOpts::new(Direction::Next, SideQuery::BothAll);
    if budget < 2 {
        return;
    }
    let mut remaining = budget;
    for lnum in start..=end {
        let Some(line) = ctx.lines.get1(lnum) else {
            break;
        };
        for hit in union_hits(union, lnum, line, 0, line.len()) {
            if remaining < 2 || ctx.cancelled() {
                return;
            }
            if !matches!(classify(ctx, line, hit, &opts, 0), Classify::Claimed(_)) {
                continue;
            }
            // The position just before each opener is also the origin
            // of the following get_prev and determines skip inversion.
            let prev_line = if hit.start0 == 0 {
                ctx.lines.get1(lnum - 1).unwrap_or("")
            } else {
                ""
            };
            let prev = pos_prev(line, prev_line, Pos::new(lnum, hit.cnum()));
            if let Some(text) = ctx.lines.get1(prev.lnum) {
                ctx.skip_at(text, prev.lnum, prev.cnum);
            }
            ctx.skip_at(line, lnum, hit.cnum());
            remaining -= 2;
        }
        if ctx.cancelled() {
            break;
        }
    }
}

/// With distinct, context-free punctuation we can rule out completed
/// siblings in one backward pass. Each pair nests independently, even on
/// malformed input such as `([)]`. Zero means an unrelated byte.
struct PlainPairs {
    opener: [u8; 256],
    depth: [usize; 128],
}

impl PlainPairs {
    fn new(bc: &BufCompiled) -> Option<Self> {
        if bc.sets.is_empty() || !matches!(bc.skip, SkipKind::Default) || bc.lists.midmap.is_some()
        {
            return None;
        }
        let mut pairs = [0; 256];
        for set in &bc.sets {
            let (open, close) = set.punctuation?;
            if pairs[open as usize] != 0 || pairs[close as usize] != 0 {
                return None;
            }
            pairs[open as usize] = open;
            pairs[close as usize] = open;
        }
        Some(Self {
            opener: pairs,
            depth: [0; 128],
        })
    }

    fn candidate(&mut self, ctx: &Ctx, cursor: Pos, walk: Pos, stopline: usize) -> Option<Pos> {
        let first = cursor.lnum.saturating_sub(stopline).max(1);
        for lnum in (first..=walk.lnum).rev() {
            if ctx.cancelled() {
                return None;
            }
            let bytes = ctx.lines.get1(lnum)?.as_bytes();
            let end = if lnum == walk.lnum {
                walk.cnum.min(bytes.len())
            } else {
                bytes.len()
            };
            for (i, &byte) in bytes[..end].iter().enumerate().rev() {
                let open = self.opener[byte as usize];
                if open == 0 {
                    continue;
                }
                if ctx.cancelled() {
                    return None;
                }
                let level = &mut self.depth[open as usize];
                if byte == open {
                    if *level == 0 {
                        return Some(Pos::new(lnum, i + 1));
                    }
                    *level -= 1;
                } else if Pos::new(lnum, i + 1) != cursor {
                    // A close exactly under the cursor still encloses it.
                    *level += 1;
                }
            }
        }
        None
    }
}

/// Port of matchup#delim#get_surrounding_impl (delim.vim:151).
/// Returns (open, close, matching list of the accepted pair).
pub fn get_surrounding(
    ctx: &Ctx,
    count: usize,
    opts: &SurroundOpts,
) -> Option<(Delim, Delim, MatchingList)> {
    let timer = ctx.state.perf.tic("delim#get_surrounding");
    let cursor = ctx.cursor()?;
    let mut last = cursor;
    let mut previous_open = Pos::new(cursor.lnum, cursor.cnum.saturating_sub(1));

    let mut counter = count as i64;
    let local = opts.local.unwrap_or(count == 0);
    let stopline = if opts.stopline > 0 {
        opts.stopline
    } else {
        ctx.gopts.delim_stopline
    };

    let bc = ctx.compiled();
    if ctx.syntax_on && matches!(bc.skip, SkipKind::Default | SkipKind::Syn { .. }) {
        ctx.syntax_skips.get_or_init(RefCell::default);
    }
    let cursor_skip = ctx.skip_at(ctx.lines.get1(cursor.lnum)?, cursor.lnum, cursor.cnum);
    let check_skip = if opts.check_skip {
        Some(true)
    } else if cursor_skip {
        Some(false)
    } else {
        None
    };

    let mut best = None;
    let mut walk = cursor;
    let mode = ctx.mode_char();
    // Syntax and arbitrary expressions can change without a text edit.
    let use_memo = ctx.tree().is_none()
        && !ctx.syntax_on
        && !bc.has_syntax_constraints
        && !matches!(bc.skip, SkipKind::Raw { .. });
    let mut plain = if use_memo { PlainPairs::new(bc) } else { None };
    if use_memo {
        let mut memo = bc.surround_memo.borrow_mut();
        // The opener records a skip flag only within 'synmaxcol', even
        // when a prefix rule is active without any syntax definitions.
        if memo.tick != ctx.lines.tick || memo.synmaxcol != ctx.synmaxcol {
            memo.tick = ctx.lines.tick;
            memo.synmaxcol = ctx.synmaxcol;
            memo.entries.clear();
        }
    }

    let mut result: Option<(Delim, Delim, MatchingList)> = None;
    // Avoid scanning speculative rows for quick, local lookups.
    let start = Instant::now();
    let mut walked = 0;
    let mut primed_from = cursor.lnum.saturating_add(1);
    while previous_open < last {
        if let Some(pairs) = &mut plain {
            let Some(candidate) = pairs.candidate(ctx, cursor, walk, stopline) else {
                break;
            };
            // Validate the opener and its counterpart through the regular
            // matcher. An unmatched opener can still have an enclosing pair.
            walk = candidate;
        }
        if ctx.tree().is_none()
            && ctx.syntax_skips.get().is_some()
            && walked >= 6
            && walk.lnum < primed_from
            && start.elapsed() >= std::time::Duration::from_millis(5)
            && cursor.lnum.saturating_sub(walk.lnum) <= walked * 8
        {
            let first = cursor.lnum.saturating_sub(stopline).max(1);
            if walk.lnum < first {
                break;
            }
            primed_from = walk.lnum.saturating_sub(SYNTAX_BLOCK_LINES - 1).max(first);
            prime_syntax(ctx, primed_from, walk.lnum);
        }
        walked += 1;
        let key = crate::state::MemoKey {
            pos: walk,
            mode,
            local,
            stopline,
            check_skip,
        };
        let cached = if use_memo {
            bc.surround_memo.borrow().entries.get(&key).cloned()
        } else {
            None
        };
        let open_opt = match cached {
            Some(v) => v,
            None => {
                let mut o = GetDelimOpts::new(
                    Direction::Prev,
                    if local {
                        SideQuery::OpenMid
                    } else {
                        SideQuery::Open
                    },
                );
                o.check_skip = check_skip;
                o.stopline = stopline;
                o.at = Some(walk);
                let d = get_delim_multi(ctx, &o);
                if use_memo && !ctx.cancelled() {
                    let mut memo = bc.surround_memo.borrow_mut();
                    if memo.entries.len() >= 4096 {
                        memo.entries.clear();
                    }
                    memo.entries.insert(key, d.clone());
                }
                d
            }
        };
        let open = match open_opt {
            Some(o) => o,
            None => break,
        };

        // No earlier classic opener can reach the cursor within its
        // matching budget. Avoid walking every sibling to the start of a file.
        if ctx.tree().is_none() && cursor.lnum.saturating_sub(open.lnum) > stopline {
            break;
        }
        if ctx.cancelled() {
            break;
        }

        let ml = get_matching(
            ctx,
            &open,
            &MatchOpts {
                stopline,
                highlighting: opts.highlighting,
            },
        );
        let ml = if ml.len() == 1 {
            MatchingList::default()
        } else {
            ml
        };

        if !ml.is_empty() {
            let seed_idx = ml.seed_index();
            let close_idx = if local {
                ml.next_of(seed_idx)
            } else {
                ml.len() - 1
            };
            let close = &ml.delims[close_idx];
            if close.end_pos() >= cursor {
                if counter <= 1 {
                    result = Some((ml.delims[seed_idx].clone(), close.clone(), ml));
                    break;
                }
                counter -= 1;
                if ctx.gopts.delim_count_fail {
                    // Text objects also need the links of the last valid pair.
                    best = Some((open.clone(), close.clone(), ml));
                }
            } else {
                last = previous_open;
                previous_open = open.pos();
            }
        } else {
            // Any earlier opener of this type would need the inner pair
            // to close first. Its search limit is no farther away, so we
            // can rule out the whole type after a failed forward scan.
            if let (Some(pairs), [byte]) = (&mut plain, open.match_.as_bytes()) {
                pairs.opener[*byte as usize] = 0;
            }
            last = previous_open;
            previous_open = open.pos();
        }

        if open.lnum == 1 && open.cnum == 1 {
            break;
        }
        let open_line = ctx.lines.get1(open.lnum).unwrap_or("");
        let prev_line = ctx.lines.get1(open.lnum.saturating_sub(1)).unwrap_or("");
        walk = pos_prev(open_line, prev_line, open.pos());
        if ctx.cancelled() {
            break;
        }
    }

    if ctx.cancelled() {
        return None;
    }
    if let Some(r) = result {
        timer.toc("accept");
        return Some(r);
    }
    if best.is_some() {
        timer.toc("bad_count");
        return best;
    }
    timer.toc("fail");
    None
}

/// Port of matchup#delim#get_surround_nearest (delim.vim:259): finds the
/// consecutive pair of matching-list entries surrounding `cur`.
pub fn get_surround_nearest(
    ml: &MatchingList,
    open_idx: usize,
    cur: Pos,
) -> Option<(usize, usize)> {
    let open = ml.delims[open_idx].pos();
    let mut prev = open;
    let mut i = ml.next_of(open_idx);
    while ml.delims[i].pos() > open {
        if prev <= cur && ml.delims[i].end_pos() >= cur {
            return Some((ml.prev_of(i), i));
        }
        prev = ml.delims[i].pos();
        i = ml.next_of(i);
    }
    None
}

/// Port of matchup#delim#jump_target (delim.vim:285): the column of the
/// last character of the delim, probing for overlapping delims.
pub fn jump_target(ctx: &Ctx, delim: &Delim) -> usize {
    if delim.match_.is_empty() {
        return delim.cnum.saturating_sub(1).max(1);
    }
    for (offset, _) in delim.match_.char_indices().rev() {
        if offset == 0 {
            break;
        }
        let column = delim.cnum + offset;
        let mut o = GetDelimOpts::new(Direction::Current, SideQuery::BothAll);
        o.at = Some(Pos::new(delim.lnum, column));
        if get_delim_multi(ctx, &o).is_none_or(|t| t.set == delim.set) {
            return column;
        }
    }
    delim.cnum.max(1)
}
