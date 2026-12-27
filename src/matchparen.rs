//! Matchparen highlighting: port of autoload/matchup/matchparen.vim
//! (highlight flow, extmark rendering, offscreen 'status' method,
//! deferred debounce timers).

use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;

use mlua::ObjectLike;
use nvim_oxi::api;
use nvim_oxi::{Array, Object};

use crate::engine::{self, Ctx, Direction, GetDelimOpts, MatchOpts};
use crate::nvimrs;
use crate::state::State;
use crate::types::{Delim, MatchingList, Pos};
use crate::words::{Side, SideQuery};

type SharedState = Rc<State>;

thread_local! {
    /// Cached `MRS_TRACE` check (-1 = not yet read): avoids an env lookup per
    /// trace call on the hot highlight/motion paths.
    static TRACE_ENABLED: std::cell::Cell<i8> = const { std::cell::Cell::new(-1) };
}

/// Whether `MRS_TRACE` file tracing is on (env read once, then cached).
pub fn trace_enabled() -> bool {
    TRACE_ENABLED.with(|c| {
        let v = c.get();
        if v >= 0 {
            return v != 0;
        }
        let on = std::env::var("MRS_TRACE").is_ok();
        c.set(on as i8);
        on
    })
}

/// Write a pre-built trace line (no-op unless `MRS_TRACE` is set). Prefer
/// `trace_with` so the message - and any FFI calls it needs - is built lazily.
pub fn trace(msg: &str) {
    if trace_enabled() {
        trace_write(msg);
    }
}

/// Lazy trace: `f` (and any `win.get_cursor()`/`ctx.cursor()` FFI it evaluates)
/// runs ONLY when `MRS_TRACE` is set, so disabled tracing costs nothing.
pub fn trace_with(f: impl FnOnce() -> String) {
    if trace_enabled() {
        trace_write(&f());
    }
}

fn trace_write(msg: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("/tmp/mrs_trace.log")
    {
        let _ = writeln!(f, "{msg}");
    }
}

thread_local! {
    /// Set once `has('vim_starting')` has been observed false. Startup never
    /// resumes, so false is terminal and safe to cache.
    static VIM_STARTING_DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `has('vim_starting')`, memoized: it is true only during startup and flips to
/// false exactly once, so after the first false the hot highlight path skips the
/// vimscript round-trip. (`state('a')` beside it stays live - it is dynamic.)
fn vim_starting() -> bool {
    VIM_STARTING_DONE.with(|done| {
        if done.get() {
            return false;
        }
        let starting =
            nvimrs::call_fn_as::<i64>("has", &Array::from_iter([nvimrs::literal(c"vim_starting")]))
                .unwrap_or(0)
                != 0;
        if !starting {
            done.set(true);
        }
        starting
    })
}

// ---------------------------------------------------------------------------
// Per-window matchparen state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
struct HighlightKey {
    bufnr: i32,
    tick: u32,
    cursor: Pos,
    mode: char,
    patterns: u64,
    syntax_on: bool,
    synmaxcol: i64,
}

struct Statusline {
    previous: String,
    installed: String,
}

struct Highlights {
    bufnr: i32,
    preview: Option<Preview>,
    statusline: Option<Statusline>,
    match_ids: Vec<i64>,
}

#[derive(Default)]
struct WinState {
    timer_id: Option<i64>,
    paused: bool,
    pulse: Option<Instant>,
    hi_time: Option<Instant>,
    last: Option<HighlightKey>,
    rendered: Option<Highlights>,
    fade_pos: Option<Pos>,
    fade_start: Option<Instant>,
    fade_timer: Option<i64>,
}

#[derive(Default)]
pub struct MatchParenState {
    wins: HashMap<i32, WinState>,
}

// ---------------------------------------------------------------------------
// highlight
// ---------------------------------------------------------------------------

/// Skip all buffer reads and pattern compilation when highlighting is off.
/// Clearing must still work after an edit crosses the large-file threshold.
pub fn highlight(state: &SharedState, force: bool, changing_insert: bool) {
    if !state.gopts().matchparen_enabled || vim_starting() {
        return;
    }
    let win = api::get_current_win().handle();
    if crate::with_ctx(state, |ctx| highlight_in(ctx, force, changing_insert)).is_none() {
        release_window(state, win);
    }
}

fn highlight_in(ctx: &Ctx, force_update: bool, changing_insert: bool) {
    let g = ctx.gopts;
    let tr = |why: &str| trace_with(|| format!("HL early-out: {why}"));
    if g.matchparen_pumvisible == 0 && pumvisible(ctx.state) {
        tr("pumvisible");
        return;
    }
    if crate::nvimrs::state_busy() {
        tr("state(a)");
        return;
    }
    if ctx.state.ft_matchparen_enabled(ctx.buf.handle()) == Some(false) {
        release_window(ctx.state, ctx.win.handle());
        return;
    }

    let insert_mode;
    let real_mode = if changing_insert {
        insert_mode = nvimrs::Scope::Vim
            .text("insertmode")
            .unwrap_or_else(|| "i".to_owned());
        insert_mode.as_str()
    } else {
        nvimrs::short_mode(&ctx.mode)
    };
    let Some(cursor) = ctx.cursor() else { return };
    let win_h = ctx.win.handle();
    // Skip parsing and arbitrary match_words expressions for positions
    // that cannot be highlighted. Clear any previous rendering first.
    let blocked = || {
        if g.matchparen_nomode.contains(real_mode) {
            return Some("nomode");
        }
        if ctx.synmaxcol != 0 && cursor.cnum as i64 > ctx.synmaxcol {
            return Some("synmaxcol");
        }
        if matches!(real_mode, "v" | "\x16") {
            let off = nvimrs::call_fn0_as::<Array>("getcurpos")
                .and_then(|cp| cp.get(3).cloned())
                .and_then(|o| i64::try_from(o).ok());
            if off == Some(i32::MAX as i64) {
                return Some("visual-block-eol");
            }
        }
        nvimrs::call_fn_as::<i64>(
            "foldclosed",
            &Array::from_iter([Object::from(cursor.lnum as i64)]),
        )
        .is_some_and(|line| line >= 0)
        .then_some("foldclosed")
    };
    if let Some(reason) = blocked() {
        if let Some(ws) = ctx.state.matchparen.borrow_mut().wins.get_mut(&win_h) {
            ws.last = None;
        }
        fade(ctx, 0, None, &mut None);
        tr(reason);
        return;
    }

    let insertmode = real_mode == "i";
    let timeout = if insertmode {
        g.matchparen_insert_timeout
    } else {
        ctx.state
            .ft_matchparen_timeout(ctx.buf.handle())
            .map_or(g.matchparen_timeout, |ms| ms as f64)
    };
    ctx.timeout_start(timeout);
    let compiled = ctx.compiled();
    if ctx.stale() {
        return;
    }
    // A raw expression can depend on arbitrary state outside the buffer.
    let cacheable = !matches!(compiled.skip, crate::skip::SkipKind::Raw { .. });
    let key = HighlightKey {
        bufnr: ctx.buf.handle(),
        tick: ctx.lines.tick,
        cursor,
        mode: real_mode.chars().next().unwrap_or('n'),
        patterns: compiled.src_hash,
        syntax_on: ctx.syntax_on,
        synmaxcol: ctx.synmaxcol,
    };
    {
        let mut mp = ctx.state.matchparen.borrow_mut();
        let ws = mp.wins.entry(win_h).or_default();
        if cacheable && !force_update && ws.last == Some(key) {
            tr("unchanged");
            return;
        }
        // When only the cursor moves within one token, fade can reuse the
        // existing rendering. Other changes may change its matching list.
        if force_update
            || !cacheable
            || ws
                .last
                .is_none_or(|last| HighlightKey { cursor, ..last } != key)
        {
            ws.fade_pos = None;
        }
        ws.last = cacheable.then_some(key);
    }

    let timer = ctx.state.perf.tic("matchparen.highlight");

    // request eventual clearing of stale matches (fade level 0)
    let mut token_save_pos: Option<Pos> = None;
    fade(ctx, 0, None, &mut token_save_pos);

    // A partial result is never a singleton or a cacheable miss. Retry on
    // the next highlight event even if the cursor has not moved.
    let cancelled = || {
        if !ctx.cancelled() {
            return false;
        }
        if let Some(ws) = ctx.state.matchparen.borrow_mut().wins.get_mut(&win_h) {
            ws.last = None;
            ws.fade_pos = None;
        }
        tr("cancelled");
        true
    };

    let mut o = GetDelimOpts::new(Direction::Current, SideQuery::BothAll);
    o.insertmode = insertmode;
    o.stopline = g.matchparen_stopline;
    o.highlighting = true;
    let current = engine::get_delim_multi(ctx, &o);
    if cancelled() {
        return;
    }
    let Some(current) = current else {
        tr("no current delim");
        return;
    };
    timer.toc("get_current");

    let ml = engine::get_matching(
        ctx,
        &current,
        &MatchOpts {
            stopline: g.matchparen_stopline,
            highlighting: true,
        },
    );
    timer.toc("get_matching");
    if cancelled() {
        return;
    }
    if ml.is_empty() {
        tr("empty matching list");
        return;
    }

    // singleton check (matchparen.vim:456-462)
    let min_len = if current.side == Side::Mid { 3 } else { 2 };
    if ml.len() < min_len && !g.matchparen_singleton {
        tr("singleton");
        return;
    }

    // prepare for (possibly) new highlights (fade level 1)
    let pos = Pos::new(current.lnum, current.cnum);
    if fade(ctx, 1, Some(pos), &mut token_save_pos) {
        tr("fade cancel");
        return;
    }

    {
        let mut mp = ctx.state.matchparen.borrow_mut();
        let ws = mp.wins.entry(win_h).or_default();
        ws.rendered = Some(Highlights {
            bufnr: ctx.buf.handle(),
            preview: None,
            statusline: None,
            match_ids: Vec::new(),
        });
        ws.hi_time = Some(Instant::now());
    }

    trace_with(|| format!("HL rendering {} delims", ml.len()));
    // pass the seed's list entry: its match_index is the list position,
    // while `current` (from get_current) still has match_index 0
    add_matches(ctx, &ml, ml.delims.get(ml.seed_index()));

    if g.matchparen_hi_background {
        highlight_background(ctx, &ml);
    }

    fade(ctx, 2, Some(pos), &mut token_save_pos);
    // Publish the preview last. A User handler can clear the rendering
    // synchronously, including the extmarks and background just installed.
    if g.matchparen_offscreen_method == "status"
        && !current.skip
        && ml.open().lnum != ml.close().lnum
    {
        do_offscreen(ctx, &ml);
    }
    timer.toc("end");
}

/// matchparen.offscreen.scrolloff handling (matchparen.vim:474). The config
/// value gates the check; `&scrolloff` below is the window *option* (a
/// different thing) used for the window-edge arithmetic.
fn offscreen_scrolling_disabled(ctx: &Ctx) -> bool {
    if ctx.gopts.matchparen_offscreen_scrolloff == 0 {
        return false;
    }
    let line = |expr| -> i64 {
        nvimrs::call_fn_as("line", &Array::from_iter([nvimrs::literal(expr)])).unwrap_or(0)
    };
    let wh: i64 = ctx.win.get_height().unwrap_or(0) as i64;
    let scrolloff: i64 = nvimrs::get_option_as("scrolloff", 0, ctx.win.handle()).unwrap_or(0);
    let cur = ctx.cursor().map(|p| p.lnum as i64).unwrap_or(0);
    let wdollar = line(c"w$");
    // line("$") is the buffer line count, already held in the snapshot
    // (Lines::total == nvim_buf_line_count), so read it with zero FFI.
    let last = ctx.lines.total as i64;
    let w0 = line(c"w0");
    wh > 2 * scrolloff && ((cur == wdollar - scrolloff && last != wdollar) || cur == w0 + scrolloff)
}

fn pumvisible(state: &State) -> bool {
    if nvimrs::call_fn0_as::<i64>("pumvisible").unwrap_or(0) != 0 {
        return true;
    }
    crate::lua::cmp_visible(state)
}

/// Port of s:matchparen.fade (matchparen.vim:206). Returns true when
/// highlighting should be canceled (level 1).
fn fade(ctx: &Ctx, level: i32, pos: Option<Pos>, token_save_pos: &mut Option<Pos>) -> bool {
    let fade_time = ctx.gopts.matchparen_deferred_fade_time;
    let win_h = ctx.win.handle();
    if !ctx.gopts.matchparen_deferred || fade_time <= 0 {
        if level <= 0 {
            clear_rendered(ctx.state, win_h);
        }
        return false;
    }
    let mut mp = ctx.state.matchparen.borrow_mut();
    let ws = mp.wins.entry(win_h).or_default();
    match level {
        0 => {
            *token_save_pos = ws.fade_pos.take();
            if ws.rendered.is_none() {
                if let Some(tid) = ws.fade_timer {
                    timer_pause(tid, true);
                }
            }
            false
        }
        1 => {
            let p = pos.unwrap();
            if *token_save_pos != Some(p) {
                if let Some(tid) = ws.fade_timer {
                    timer_pause(tid, true);
                }
                drop(mp);
                clear_rendered(ctx.state, win_h);
                false
            } else {
                ws.fade_pos = Some(p);
                true
            }
        }
        _ => {
            let p = pos.unwrap();
            if ws.fade_pos != Some(p) {
                ws.fade_pos = Some(p);
                ws.fade_start = Some(Instant::now());
                if ws.fade_timer.is_none() {
                    if let Ok(tid) = timer_start(ctx.state, fade_time, |t| &t.fade) {
                        ws.fade_timer = Some(tid);
                    }
                } else if let Some(tid) = ws.fade_timer {
                    timer_pause(tid, false);
                }
            }
            false
        }
    }
}

// ---------------------------------------------------------------------------
// highlight_deferred + timers
// ---------------------------------------------------------------------------

/// Port of s:matchparen.highlight_deferred (matchparen.vim:293).
pub fn highlight_deferred(state: &SharedState) {
    let g = state.gopts();
    if !g.matchparen_enabled {
        return;
    }
    if !g.matchparen_deferred || g.matchparen_deferred_show_delay <= 0 {
        highlight(state, false, false);
        return;
    }
    let win_h = api::get_current_win().handle();
    let show_delay = g.matchparen_deferred_show_delay;
    let mut mp = state.matchparen.borrow_mut();
    let ws = mp.wins.entry(win_h).or_default();
    if ws.timer_id.is_none() {
        match timer_start(state, show_delay, |t| &t.show) {
            Ok(tid) => {
                ws.timer_id = Some(tid);
                ws.paused = false;
            }
            Err(_) => return,
        }
    }
    ws.pulse = Some(Instant::now());
    if ws.paused {
        if let Some(tid) = ws.timer_id {
            timer_pause(tid, false);
        }
        ws.paused = false;
    }
}

/// Repeat until paused by the callback. The same native Rust handler can
/// be shared by every window without allocating another callback.
fn timer_start(
    state: &State,
    delay_ms: i64,
    select: fn(&crate::lua::Runtime) -> &mlua::Function,
) -> Result<i64, ()> {
    let rt = state.runtime.get().ok_or(())?;
    rt.funcs
        .call_function::<i64>("timer_start", (delay_ms, select(rt), &rt.repeat))
        .ok()
        .filter(|&id| id >= 0)
        .ok_or(())
}

fn timer_pause(tid: i64, pause: bool) {
    let p = if pause { 1i64 } else { 0i64 };
    let args = Array::from_iter([Object::from(tid), Object::from(p)]);
    let _ = nvimrs::call_fn_as::<i64>("timer_pause", &args);
}

/// Vim timer callback (deferred debounce), port of s:timer_callback
/// (matchparen.vim:173).
pub fn timer_callback(state: &SharedState, tid: i64) {
    let win_h = api::get_current_win().handle();
    if state
        .matchparen
        .borrow()
        .wins
        .get(&win_h)
        .and_then(|ws| ws.timer_id)
        != Some(tid)
    {
        timer_pause(tid, true);
        return;
    }

    let g = state.gopts();
    let show_delay = g.matchparen_deferred_show_delay as f64;
    let hide_delay = g.matchparen_deferred_hide_delay as f64;

    let action = {
        let mp = state.matchparen.borrow();
        match mp.wins.get(&win_h) {
            Some(ws) => {
                let elapsed = ws
                    .pulse
                    .map(|p| p.elapsed().as_secs_f64() * 1000.0)
                    .unwrap_or(f64::MAX);
                if elapsed >= show_delay {
                    Some(1u8)
                } else if ws.rendered.is_some() {
                    let helapsed = ws
                        .hi_time
                        .map(|p| p.elapsed().as_secs_f64() * 1000.0)
                        .unwrap_or(0.0);
                    if helapsed >= hide_delay {
                        Some(2u8)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            None => None,
        }
    };

    match action {
        Some(1) => {
            timer_pause(tid, true);
            if let Some(ws) = state.matchparen.borrow_mut().wins.get_mut(&win_h) {
                ws.paused = true;
            }
            highlight(state, false, false);
        }
        Some(2) => {
            clear_rendered(state, win_h);
            if let Some(ws) = state.matchparen.borrow_mut().wins.get_mut(&win_h) {
                ws.last = None;
            }
        }
        _ => {}
    }
}

/// Fade timer callback (matchparen.vim:273).
pub fn fade_timer_callback(state: &SharedState, tid: i64) {
    let win_h = api::get_current_win().handle();
    let fade_time = state.gopts().matchparen_deferred_fade_time as f64;
    let active = {
        let mp = state.matchparen.borrow();
        mp.wins
            .get(&win_h)
            .filter(|ws| ws.fade_timer == Some(tid) && ws.rendered.is_some())
            .and_then(|ws| ws.fade_start)
    };
    if let Some(start) = active {
        if start.elapsed().as_secs_f64() * 1000.0 < fade_time {
            return;
        }
        clear_rendered(state, win_h);
    }
    timer_pause(tid, true);
}

// Clearing needs no matching context. Take the old state before restoring
// options or invoking User autocmds, both of which can re-enter the plugin.
fn clear_rendered(state: &State, win_h: i32) {
    let old = state
        .matchparen
        .borrow_mut()
        .wins
        .get_mut(&win_h)
        .and_then(|ws| ws.rendered.take());
    if let Some(old) = old {
        old.clear(state, win_h);
    }
}

impl Highlights {
    fn clear(self, state: &State, win_h: i32) {
        let mut buf = api::Buffer::from(self.bufnr);
        let _ = buf.clear_namespace(
            state.runtime.get().expect("initialized plugin").namespace,
            ..,
        );
        for id in self.match_ids {
            let args = Array::from_iter([Object::from(id), Object::from(win_h as i64)]);
            let _ = nvimrs::call_fn_as::<i64>("matchdelete", &args);
        }
        if let Some(status) = self.statusline {
            // Respect a statusline set by the user while the preview was visible.
            if nvimrs::local_option_string("statusline", win_h).as_ref() == Some(&status.installed)
            {
                nvimrs::set_option_local("statusline", win_h, &status.previous);
            }
            crate::lua::user_event(state, "MatchupOffscreenLeave");
        }
    }
}

fn stop_timer(tid: i64) {
    let _ = nvimrs::call_fn_as::<i64>("timer_stop", &Array::from_iter([Object::from(tid)]));
}

pub(crate) fn release_window(state: &State, win_h: i32) {
    let ws = state.matchparen.borrow_mut().wins.remove(&win_h);
    if let Some(ws) = ws {
        for tid in [ws.timer_id, ws.fade_timer].into_iter().flatten() {
            stop_timer(tid);
        }
        if let Some(old) = ws.rendered {
            old.clear(state, win_h);
        }
    }
}

pub fn clear(state: &State) {
    release_window(state, api::get_current_win().handle());
}

pub fn reset(state: &State) {
    let wins: Vec<_> = state.matchparen.borrow().wins.keys().copied().collect();
    for h in wins {
        release_window(state, h);
    }
}

// ---------------------------------------------------------------------------
// rendering
// ---------------------------------------------------------------------------

fn wordish(d: &Delim) -> bool {
    // match !~? '^[[:punct:]]\{1,3\}$'
    let n = d.match_.chars().count();
    !(1..=3).contains(&n) || !d.match_.chars().all(|c| c.is_ascii_punctuation())
}

/// Port of s:add_matches (matchparen.vim:1188), nvim >= 0.5 path.
pub fn add_matches(ctx: &Ctx, ml: &MatchingList, current: Option<&Delim>) {
    let ns = ctx
        .state
        .runtime
        .get()
        .expect("initialized plugin")
        .namespace;
    let sarg = |s| Array::from_iter([nvimrs::literal(s)]);
    let mwc = || {
        if nvimrs::call_fn_as::<i64>("hlexists", &sarg(c"MatchWordCur")).unwrap_or(0) != 0 {
            return c"MatchWordCur";
        }
        let mw = nvimrs::call_fn_as::<i64>("hlID", &sarg(c"MatchWord")).unwrap_or(0);
        let trans = nvimrs::call_fn_as::<i64>("synIDtrans", &Array::from_iter([Object::from(mw)]))
            .unwrap_or(0);
        let mp = nvimrs::call_fn_as::<i64>("hlID", &sarg(c"MatchParen")).unwrap_or(0);
        if trans == mp {
            c"MatchParenCur"
        } else {
            c"MatchWord"
        }
    };

    let buf = ctx.buf.handle();
    for corr in &ml.delims {
        if corr.match_.is_empty() {
            if ctx.gopts.ts_disable_virtual_text {
                continue;
            }
            // empty-match sentinel: render as virtual text like the
            // treesitter scope-end marker (matchparen.vim:1210-1221).
            let open_match = ml.delims.first().map(|d| d.match_.as_str()).unwrap_or("");
            let group = if nvimrs::call_fn_as::<i64>("hlexists", &sarg(c"MatchupVirtualText"))
                .unwrap_or(0)
                != 0
            {
                c"MatchupVirtualText"
            } else {
                c"Normal"
            };
            let text = format!(" {} {}", ctx.gopts.matchparen_end_sign, open_match);
            nvimrs::add_overlay(
                buf,
                ns,
                group,
                corr.lnum.saturating_sub(1),
                corr.cnum.saturating_sub(1),
                &text,
            );
            continue;
        }
        let group = match current {
            Some(cur) if corr.match_index == cur.match_index => {
                if wordish(corr) {
                    mwc()
                } else {
                    c"MatchParenCur"
                }
            }
            _ => {
                if wordish(corr) {
                    c"MatchWord"
                } else {
                    c"MatchParen"
                }
            }
        };
        let c0 = corr.cnum.saturating_sub(1);
        nvimrs::add_highlight(
            buf,
            ns,
            group,
            corr.lnum.saturating_sub(1),
            c0..c0 + corr.match_.len(),
        );
    }
}

/// Port of s:highlight_background (matchparen.vim:1257).
fn highlight_background(ctx: &Ctx, ml: &MatchingList) {
    if ml.len() < 2 {
        return;
    }
    let open = ml.open();
    let close = ml.close();
    if open.match_.is_empty() {
        return;
    }
    let (l1, c1) = (open.lnum, open.cnum);
    let (l2, c2) = (close.lnum, close.end_pos().cnum);
    if l1 == l2 && c1 > c2 {
        return;
    }
    let pat = if l1 == l2 {
        format!(r"\%{}l\&\%{}c.*\%{}c.", l1, c1, c2)
    } else {
        format!(
            r"\%>{}l\(.\+\|^$\)\%<{}l\|\%{}l\%>{}c.\+\|\%{}l.\+\%<{}c.",
            l1,
            l2,
            l1,
            c1 - 1,
            l2,
            c2 + 1
        )
    };
    let Some(rt) = ctx.state.runtime.get() else {
        return;
    };
    if let Ok(id) = rt
        .funcs
        .call_function::<i64>("matchadd", ("MatchBackground", pat, -1))
    {
        let mut mp = ctx.state.matchparen.borrow_mut();
        if let Some(rendered) = mp
            .wins
            .get_mut(&ctx.win.handle())
            .and_then(|ws| ws.rendered.as_mut())
        {
            rendered.match_ids.push(id);
        }
    }
}

// ---------------------------------------------------------------------------
// offscreen 'status' method
// ---------------------------------------------------------------------------

/// Track both endpoints so a scroll can reveal a preview as well as hide it.
/// The displayed text depends on window width only while a preview is visible.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Preview {
    open: usize,
    close: usize,
    target: Option<usize>,
    width: u32,
}

impl Preview {
    fn current(win: &api::Window, open: usize, close: usize) -> Option<Self> {
        let line =
            |expr| nvimrs::call_fn_as::<usize>("line", &Array::from_iter([nvimrs::literal(expr)]));
        let target = if close > line(c"w$")? {
            Some(close)
        } else if open < line(c"w0")? {
            Some(open)
        } else {
            None
        };
        let width = if target.is_some() {
            win.get_width().ok()?
        } else {
            0
        };
        Some(Self {
            open,
            close,
            target,
            width,
        })
    }
}

pub(crate) fn refresh_viewport(state: &SharedState) {
    let win = api::get_current_win();
    let preview = state
        .matchparen
        .borrow()
        .wins
        .get(&win.handle())
        .and_then(|ws| ws.rendered.as_ref()?.preview);
    let Some(previous) = preview else { return };
    if Preview::current(&win, previous.open, previous.close).is_some_and(|now| now != previous) {
        highlight(state, true, false);
    }
}

fn do_offscreen(ctx: &Ctx, ml: &MatchingList) {
    let Some(preview) = Preview::current(&ctx.win, ml.open().lnum, ml.close().lnum) else {
        return;
    };
    let win_h = ctx.win.handle();
    {
        let mut mp = ctx.state.matchparen.borrow_mut();
        let Some(rendered) = mp.wins.get_mut(&win_h).and_then(|ws| ws.rendered.as_mut()) else {
            return;
        };
        rendered.preview = Some(preview);
    }
    let Some(target) = preview.target else { return };
    if offscreen_scrolling_disabled(ctx) || ctx.win.get_height().unwrap_or(0) == 0 {
        return;
    }
    let offscreen = if target == preview.close {
        ml.close()
    } else {
        ml.open()
    };
    let (sl, _) = status_str(ctx, ml, offscreen, false);
    let Some(previous) = nvimrs::local_option_string("statusline", win_h) else {
        return;
    };
    {
        let mut mp = ctx.state.matchparen.borrow_mut();
        let Some(rendered) = mp.wins.get_mut(&win_h).and_then(|ws| ws.rendered.as_mut()) else {
            return;
        };
        rendered.statusline = Some(Statusline {
            previous,
            installed: sl.clone(),
        });
    }
    if nvimrs::set_option_local("statusline", win_h, &sl) {
        crate::lua::user_event(ctx.state, "MatchupOffscreenEnter");
    }
}

/// Port of matchup#quirks#status_adjust (quirks.vim:41).
fn status_adjust(ctx: &Ctx, ml: &MatchingList, offscreen: &Delim) -> isize {
    if offscreen.match_ != "{" || !isclike(ctx.buf.handle()) {
        return 0;
    }
    let close = ml.close();
    let indent = |lnum: usize| -> i64 {
        nvimrs::call_fn_as("indent", &Array::from_iter([Object::from(lnum as i64)])).unwrap_or(0)
    };
    let a = indent(offscreen.lnum);
    let b = indent(close.lnum);
    let line = ctx.lines.get1(offscreen.lnum).unwrap_or("");
    let prefix = &line[..offscreen.cnum.saturating_sub(1).min(line.len())];
    let target = if prefix.trim().is_empty() {
        a
    } else if a != b {
        b
    } else {
        return 0;
    };
    for adjust in 1..=9isize {
        let lnum = offscreen.lnum as isize - adjust;
        if lnum < 1 {
            break;
        }
        let l = ctx.lines.get1(lnum as usize).unwrap_or("");
        if l.trim().is_empty() {
            break;
        }
        let t = l.trim_start();
        if indent(lnum as usize) == target
            && !t.starts_with('#')
            && !t.starts_with("/*")
            && !t.starts_with("//")
        {
            return -adjust;
        }
    }
    0
}

fn isclike(buf: i32) -> bool {
    let ft: String = nvimrs::option_string("filetype", buf, 0).unwrap_or_default();
    let first = ft.split('.').next().unwrap_or("");
    matches!(
        first,
        "arduino"
            | "c"
            | "cpp"
            | "cuda"
            | "ld"
            | "php"
            | "go"
            | "javascript"
            | "typescript"
            | "javascriptreact"
            | "typescriptreact"
    )
}

/// Port of s:format_gutter (matchparen.vim:1016).
fn format_gutter(ctx: &Ctx, lnum: usize) -> (String, usize) {
    let win = ctx.win.handle();
    // 'number'/'relativenumber' are *boolean* options: nvim returns a Boolean
    // Object, so they must be read as bool. Reading them as i64 fails the
    // FromObject conversion and silently yields 0/false, which would drop the
    // gutter's line-number column. 'numberwidth' is a genuine integer option.
    let opt_i = |name: &str| -> i64 { nvimrs::get_option_as(name, 0, win).unwrap_or(0) };
    let opt_b =
        |name: &str| -> bool { nvimrs::get_option_as::<bool>(name, 0, win).unwrap_or(false) };
    let wincol: i64 = nvimrs::call_fn0_as("wincol").unwrap_or(1);
    let virtcol: i64 =
        nvimrs::call_fn_as("virtcol", &Array::from_iter([nvimrs::literal(c".")])).unwrap_or(1);
    let mut padding = wincol - virtcol;
    let mut cells = 0;
    let number = opt_b("number");
    let relativenumber = opt_b("relativenumber");
    let numberwidth = opt_i("numberwidth");
    // &foldcolumn is a string option; vim coerces it numerically ("2"->2, "auto"->0).
    let foldcolumn: i64 = nvimrs::option_string("foldcolumn", 0, win)
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let foldlevel: i64 =
        nvimrs::call_fn_as("foldlevel", &Array::from_iter([Object::from(lnum as i64)]))
            .unwrap_or(0);
    // line('.') is just the cursor row; read it natively via ctx.cursor()
    // (nvim_win_get_cursor) instead of a vimscript line('.') round-trip.
    let curline: usize = ctx.cursor().map(|p| p.lnum).unwrap_or(0);

    let mut sl = String::new();
    let direction = lnum < curline;

    if number || relativenumber {
        // 'numberwidth' includes a separator. The minimum width depends
        // on the number of lines, never on the contents of the last line.
        let nw = ctx
            .lines
            .total
            .to_string()
            .len()
            .max((numberwidth - 1).max(0) as usize);
        cells += nw + 1;
        let linenr = if relativenumber {
            (lnum as i64 - curline as i64).abs()
        } else {
            lnum as i64
        };
        sl = format!("{linenr:>nw$}");
        if direction {
            sl = format!("%#Search#{sl}∆%#Normal#");
        } else {
            sl = format!("%#CursorLineNr#{sl} %#Normal#");
        }
        padding -= nw as i64 + 1;
    }

    if sl.is_empty() && direction {
        cells += 1;
        sl = "%#Search#∆%#Normal#".to_string();
        padding -= 1;
        if padding == -1 {
            let ind: i64 =
                nvimrs::call_fn_as("indent", &Array::from_iter([Object::from(lnum as i64)]))
                    .unwrap_or(1);
            if ind == 0 {
                padding = 0;
            }
        }
    }

    let mut fdcstr = String::new();
    if foldcolumn > 0 {
        let fdc = (foldcolumn - 1).max(1);
        let inner_bars = if foldlevel <= fdc {
            "|".repeat(foldlevel.max(0) as usize)
        } else {
            "|".repeat(fdc as usize)
        };
        let mut inner = inner_bars;
        while inner.chars().count() < foldcolumn as usize {
            inner.push(' ');
        }
        cells += inner.len();
        padding -= inner.len() as i64;
        fdcstr = format!("%#FoldColumn#{inner}%#Normal#");
    } else if sl.is_empty() {
        sl = "%#Normal#".to_string();
    }

    let pad = if padding > 0 {
        " ".repeat(padding as usize)
    } else {
        String::new()
    };
    (format!("{fdcstr}{pad}{sl}"), cells + pad.len())
}

/// Port of matchup#matchparen#status_str (matchparen.vim:1067).
/// Returns (statusline string, adjusted lnum).
pub fn status_str(
    ctx: &Ctx,
    ml: &MatchingList,
    offscreen: &Delim,
    compact: bool,
) -> (String, usize) {
    let adjust = status_adjust(ctx, ml, offscreen);
    let lnum = (offscreen.lnum as isize + adjust).max(1) as usize;
    let line = ctx.lines.get1(lnum).unwrap_or("");
    let (mut out, gutter) = if compact {
        (String::new(), 0)
    } else {
        format_gutter(ctx, lnum)
    };
    let width = ctx.win.get_width().unwrap_or(80).min(300) as usize;
    let mut room = width.saturating_sub(gutter);
    if adjust != 0 {
        room = room.saturating_sub(
            3 + nvimrs::strwidth(&offscreen.match_).unwrap_or(offscreen.match_.len()),
        );
    }

    // Neovim positions are byte columns, while statusline width is measured
    // in screen cells. Only visit visible characters and query syntax lazily.
    let mut used = 0;
    let mut last_hi = String::new();
    let mut last_width = None;
    let mut tabstop = None;
    let mut trimming = compact;
    let match_hi = if wordish(offscreen) {
        "MatchWord"
    } else {
        "MatchParen"
    };
    for (byte, ch) in line.char_indices() {
        if trimming && matches!(ch, ' ' | '\t') {
            continue;
        }
        trimming = false;
        let cells = match ch {
            '\t' => {
                let ts = *tabstop.get_or_insert_with(|| {
                    nvimrs::get_option_as::<i64>("tabstop", ctx.buf.handle(), 0)
                        .unwrap_or(8)
                        .max(1) as usize
                });
                ts - used % ts
            }
            '\0'..='\x1f' | '\x7f' => 2,
            _ if ch.is_ascii() => 1,
            _ => match last_width {
                Some((previous, cells)) if previous == ch => cells,
                _ => {
                    let cells = nvimrs::strwidth(&line[byte..byte + ch.len_utf8()]).unwrap_or(1);
                    last_width = Some((ch, cells));
                    cells
                }
            },
        };
        if used + cells > room {
            break;
        }
        used += cells;
        let col = byte + 1;
        let name;
        let hi = if adjust == 0
            && (offscreen.cnum..offscreen.cnum + offscreen.match_.len()).contains(&col)
        {
            match_hi
        } else if ch.is_ascii_control() {
            "SpecialKey"
        } else if ctx.syntax_on && (ctx.synmaxcol == 0 || col as i64 <= ctx.synmaxcol) {
            name = crate::skip::syn_name(lnum, col, true);
            if name.is_empty() {
                "Normal"
            } else {
                name.as_str()
            }
        } else {
            "Normal"
        };
        if hi != last_hi {
            out.push_str("%#");
            out.push_str(hi);
            out.push('#');
            last_hi.clear();
            last_hi.push_str(hi);
        }
        match ch {
            '\t' => out.extend(std::iter::repeat_n(' ', cells)),
            '\0'..='\x1f' | '\x7f' => {
                out.push('^');
                out.push((ch as u8 ^ 0x40) as char);
            }
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }

    out.truncate(out.trim_end_matches(' ').len());
    out.push_str("%<%#Normal#");
    if adjust != 0 {
        out.push_str(&format!(
            "%#LineNr# … %#Normal#%#MatchParen#{}%#Normal#",
            offscreen.match_.replace('%', "%%")
        ));
    }
    if ml.close().match_.is_empty() {
        let hi = if wordish(ml.open()) {
            "MatchWord"
        } else {
            "MatchParen"
        };
        out.push_str(&format!(
            " {} %#{}#{}%#Normal#",
            ctx.gopts.matchparen_end_sign.replace('%', "%%"),
            hi,
            ml.open().match_.replace('%', "%%")
        ));
    }
    (out, lnum)
}
