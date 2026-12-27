//! Motions for `%`, `g%`, `[%`, `]%`, `z%`, `Z%` and insert-mode `<C-G>%`.
//! Port of autoload/matchup/motion.vim.

use crate::nvimrs::normal;
use nvim_oxi::Array;

use crate::engine::{self, Ctx, Direction, GetDelimOpts, MatchOpts, SurroundOpts};
use crate::types::{pos_next, pos_prev, Delim, Pos};
use crate::words::SideQuery;

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

pub(crate) fn set_cursor(win: &mut nvim_oxi::api::Window, ctx: &Ctx, p: Pos) {
    // Neovim uses zero-based byte columns. Forced exclusive motions can
    // reach column zero or the middle of a multibyte character.
    let col = p.cnum.saturating_sub(1);
    let col = ctx
        .lines
        .get1(p.lnum)
        .map_or(col, |line| line.floor_char_boundary(col));
    let r = win.set_cursor(p.lnum, col);
    crate::matchparen::trace_with(|| {
        format!(
            "set_cursor({},{}) -> {:?} now {:?}",
            p.lnum,
            col + 1,
            r.as_ref().err().map(|e| format!("{e:?}")),
            win.get_cursor()
        )
    });
}

/// Start a selection only after the motion has a valid destination. Starting
/// visual mode before the search makes a failed d% delete the current byte.
fn select_for_operator(force: &str) {
    normal(if force.is_empty() { "v" } else { force });
}

#[derive(Debug)]
struct Vars {
    count: i64,
    count1: i64,
    operator: String,
    selection: String,
    foldopen: String,
    startofline: bool,
}

fn read_vars(ctx: &Ctx) -> Vars {
    use crate::nvimrs::{get_option_as, option_string, Scope};
    let count = Scope::Vim.number("count").unwrap_or(0);
    // v:operator is sticky. Read it only during an actual pending operator,
    // before entering Visual mode changes the count and forced motion type.
    let operator = if ctx.mode.starts_with("no") {
        Scope::Vim.text("operator").unwrap_or_default()
    } else {
        String::new()
    };
    Vars {
        count,
        count1: count.max(1),
        operator,
        selection: option_string("selection", 0, 0).unwrap_or_default(),
        foldopen: option_string("foldopen", 0, 0).unwrap_or_default(),
        startofline: get_option_as::<bool>("startofline", 0, 0).unwrap_or(false),
    }
}

/// Ensure visual mode is active for a visual mapping callback (the
/// original re-enters with `normal! gv` after `:<c-u>`).
fn ensure_visual() {
    let m: String = crate::nvimrs::get_mode().unwrap_or_default();
    if !m.starts_with('v') && !m.starts_with('V') && !m.contains('\x16') && !m.starts_with("^V") {
        normal("gv");
    }
}

fn in_indentexpr() -> bool {
    let args = Array::from_iter([crate::nvimrs::literal(c"<stack>")]);
    crate::nvimrs::call_string("expand", &args).is_some_and(|stack| stack.contains("GetVimIndent"))
}

/// Port of matchup#pos#next_eol (pos.vim:49).
pub(crate) fn pos_next_eol(ctx: &Ctx, p: Pos) -> Pos {
    let line = ctx.lines.get1(p.lnum).unwrap_or("");
    if p.cnum > line.len() {
        return Pos::new(p.lnum + 1, 1);
    }
    let next = pos_next(line, p);
    if next.lnum > p.lnum {
        Pos::new(p.lnum, line.len() + 1)
    } else {
        next
    }
}

/// Port of matchup#pos#prev_eol (pos.vim:77).
fn pos_prev_eol(ctx: &Ctx, p: Pos) -> Pos {
    if p.cnum <= 1 && p.lnum > 1 {
        let prev = ctx.lines.get1(p.lnum - 1).unwrap_or("");
        Pos::new(p.lnum - 1, prev.len() + 1)
    } else {
        let line = ctx.lines.get1(p.lnum).unwrap_or("");
        let prev_line = ctx.lines.get1(p.lnum.saturating_sub(1)).unwrap_or("");
        pos_prev(line, prev_line, p)
    }
}

fn in_whitespace(ctx: &Ctx, p: Pos) -> bool {
    ctx.lines
        .get1(p.lnum)
        .and_then(|line| line.get(p.cnum.saturating_sub(1)..))
        .and_then(|rest| rest.chars().next())
        .is_some_and(char::is_whitespace)
}

/// Vim's indentation consists of spaces and tabs. An empty line has no
/// character at column one, and any non-ASCII byte ends the indentation.
pub(crate) fn in_indent(ctx: &Ctx, p: Pos) -> bool {
    p.cnum > 0
        && ctx
            .lines
            .get1(p.lnum)
            .and_then(|line| line.as_bytes().get(..p.cnum))
            .is_some_and(|prefix| prefix.iter().all(|b| matches!(b, b' ' | b'\t')))
}

// ---------------------------------------------------------------------------
// % and g%
// ---------------------------------------------------------------------------

/// A forced characterwise % motion (e.g. dv%) excludes the high endpoint.
/// Neovim's exclusive-linewise rule moves a column-one endpoint back to
/// the previous line, selecting whole lines when the range starts in its
/// indentation. Construct the same selection in either direction.
fn select_exclusive(ctx: &Ctx, start: Pos, end: Pos, selection: &str) -> bool {
    if start == end {
        return false;
    }
    let (first, end) = (start.min(end), start.max(end));
    let linewise = end.cnum == 1 && before_is_indent(ctx, first);
    let mut last = if linewise {
        Pos::new(end.lnum - 1, 1)
    } else {
        let line = ctx.lines.get1(end.lnum).unwrap_or("");
        let prev = ctx.lines.get1(end.lnum.saturating_sub(1)).unwrap_or("");
        pos_prev(line, prev, end)
    };
    if !linewise && selection == "exclusive" {
        last = pos_next_eol(ctx, last);
    }
    let mut win = ctx.win.clone();
    select_for_operator(if linewise { "V" } else { "v" });
    set_cursor(&mut win, ctx, first);
    normal("o");
    set_cursor(&mut win, ctx, last);
    true
}

fn before_is_indent(ctx: &Ctx, pos: Pos) -> bool {
    let line = ctx.lines.get1(pos.lnum).unwrap_or("");
    let prefix = pos.cnum.saturating_sub(1).min(line.len());
    line.as_bytes()[..prefix]
        .iter()
        .all(|b| matches!(b, b' ' | b'\t'))
}

/// If both outer margins are blank, delete complete lines, including at
/// EOF where a characterwise selection cannot reach the final newline.
pub(crate) fn covers_lines(ctx: &Ctx, first: Pos, last: Pos) -> bool {
    first.lnum < last.lnum
        && before_is_indent(ctx, first)
        && ctx.lines.get1(last.lnum).is_some_and(|line| {
            line[line.ceil_char_boundary(last.cnum)..]
                .bytes()
                .all(|b| matches!(b, b' ' | b'\t'))
        })
}

/// Port of matchup#motion#find_matching_pair (motion.vim:24).
pub fn find_matching_pair(ctx: &Ctx, visual: bool, down: bool) -> bool {
    use crate::matchparen::{trace, trace_with};
    let vars = read_vars(ctx);
    trace_with(|| {
        format!(
            "FMP start visual={visual} down={down} count={} count1={} op={vars:?} cursor={:?}",
            vars.count,
            vars.count1,
            ctx.cursor()
        )
    });
    let force = ctx.mode.strip_prefix("no").unwrap_or("");
    let is_oper = !vars.operator.is_empty();

    if visual && !is_oper {
        ensure_visual();
    }

    if down
        && ctx.gopts.motion_override_npercent < 100
        && vars.count > ctx.gopts.motion_override_npercent
    {
        if visual && is_oper {
            normal("V");
        }
        normal(&format!("{}%", vars.count));
        return true;
    }

    if in_indentexpr() {
        ctx.timeout_start(300.0);
        let cur: i64 =
            crate::nvimrs::call_fn_as("col", &Array::from_iter([crate::nvimrs::literal(c".")]))
                .unwrap_or(0);
        let end: i64 =
            crate::nvimrs::call_fn_as("col", &Array::from_iter([crate::nvimrs::literal(c"$")]))
                .unwrap_or(0);
        let col: i64 = if cur >= end { 1 } else { 0 };
        if !vars.startofline && col != 0 {
            normal("^");
        }
    } else {
        ctx.timeout_start(1000.0);
    }

    let mut o = GetDelimOpts::new(Direction::Current, SideQuery::BothAll);
    let delim = match engine::get_delim_multi(ctx, &o) {
        Some(d) => d,
        None => {
            trace("FMP current empty, trying next");
            o = GetDelimOpts::new(Direction::Next, SideQuery::BothAll);
            match engine::get_delim_multi(ctx, &o) {
                Some(d) => d,
                None => {
                    trace("FMP no delim at all");
                    return false;
                }
            }
        }
    };
    trace_with(|| {
        format!(
            "FMP delim {} {} {:?} side={:?}",
            delim.lnum, delim.cnum, delim.match_, delim.side
        )
    });

    let ml = engine::get_matching(
        ctx,
        &delim,
        &MatchOpts {
            stopline: 0,
            highlighting: false,
        },
    );
    let min_len = if delim.side == crate::words::Side::Mid {
        3
    } else {
        2
    };
    trace_with(|| format!("FMP ml len {}", ml.len()));
    if ml.len() < min_len {
        trace("FMP ml too short");
        return false;
    }

    let idx = ml.advance(ml.seed_index(), down, vars.count1 as usize);
    let target = &ml.delims[idx];
    trace_with(|| {
        format!(
            "FMP target {} {} {:?} side={:?} idx={idx}",
            target.lnum, target.cnum, target.match_, target.side
        )
    });

    let Some(start_pos) = ctx.cursor() else {
        return false;
    };
    if !ctx.gopts.motion_keepjumps {
        normal("m`");
    }
    let linewise_delete = vars.operator == "d"
        && force.is_empty()
        && if start_pos < target.pos() {
            covers_lines(ctx, start_pos, target.end_pos())
        } else {
            covers_lines(ctx, target.pos(), start_pos)
        };
    if is_oper {
        if force == "v" {
            return select_exclusive(ctx, start_pos, target.pos(), &vars.selection);
        }
        select_for_operator(if linewise_delete { "V" } else { force });
    }
    let forward = (down && target.side != crate::words::Side::Open)
        || target.side == crate::words::Side::Close;

    // go to the end of the delimiter, if necessary
    let mut column = target.cnum;
    if ctx.gopts.motion_cursor_end && !is_oper && forward {
        column = engine::jump_target(ctx, target);
    }

    // column position of last character in match
    let eom = target.cnum + target.end_offset();

    let mut lnum = target.lnum;
    if is_oper && forward {
        column = eom;
    }
    let mut win = ctx.win.clone();

    // adjustments for 'selection' option
    if forward && visual && !linewise_delete && force != "V" && vars.selection == "exclusive" {
        let p = pos_next_eol(ctx, Pos::new(lnum, column));
        lnum = p.lnum;
        column = p.cnum;
    }
    if !forward && is_oper && !linewise_delete && force != "V" && vars.selection == "exclusive" {
        normal("o");
        let cur = ctx.cursor().unwrap_or(start_pos);
        let p = pos_next_eol(ctx, cur);
        set_cursor(&mut win, ctx, p);
        normal("o");
    }

    trace_with(|| format!("FMP set_cursor ({lnum},{column})"));
    set_cursor(&mut win, ctx, Pos::new(lnum, column));
    trace_with(|| format!("FMP after set_cursor: {:?}", ctx.cursor()));

    if vars.foldopen.contains("percent") {
        normal("zv");
        trace_with(|| format!("FMP after zv: {:?}", ctx.cursor()));
    }
    true
}

// ---------------------------------------------------------------------------
// [% and ]%
// ---------------------------------------------------------------------------

/// Port of matchup#motion#find_unmatched (motion.vim:164).
pub fn find_unmatched(ctx: &Ctx, visual: bool, down: bool, timeout: f64) -> bool {
    let timer = ctx.state.perf.tic("motion#find_unmatched");
    let vars = read_vars(ctx);
    let force = ctx.mode.strip_prefix("no").unwrap_or("");
    let is_oper = !vars.operator.is_empty();
    let exclusive = is_oper && force != "v" && force != "\x16";

    let mut count = vars.count1;

    if visual && !is_oper {
        ensure_visual();
    }

    ctx.timeout_start(timeout);

    let mut new_pos: Option<Pos> = None;
    let mut found_delim: Option<Delim> = None;

    for tries in 0..3i64 {
        let c = if tries > 0 { count } else { 1 } as usize;
        let opts = SurroundOpts {
            local: Some(false),
            stopline: 0,
            check_skip: false,
            highlighting: false,
        };
        let (open, close, _ml) = match engine::get_surrounding(ctx, c, &opts) {
            Some(r) => r,
            None => {
                timer.toc(["fail0", "fail1", "fail2"][tries as usize]);
                return false;
            }
        };

        let delim = if down { close } else { open };
        let save_pos = match ctx.cursor() {
            Some(p) => p,
            None => return false,
        };
        let mut np = Pos::new(delim.lnum, delim.cnum);

        // this is an exclusive motion, ]%
        if delim.side == crate::words::Side::Close {
            if exclusive {
                np = pos_prev_eol(ctx, np);
            } else {
                np.cnum += delim.end_offset();
            }
        }

        // if the cursor didn't move, increment count
        if save_pos == np {
            count += 1;
        } else if tries > 0 {
            new_pos = Some(np);
            found_delim = Some(delim);
            break;
        }

        if count <= 1 {
            new_pos = Some(np);
            found_delim = Some(delim);
            break;
        }
        new_pos = Some(np);
        found_delim = Some(delim);
    }

    let mut new_pos = match new_pos {
        Some(p) => p,
        None => return false,
    };
    let delim = match found_delim {
        Some(d) => d,
        None => return false,
    };

    let mut win = ctx.win.clone();

    if is_oper {
        select_for_operator(force);
    }
    if down && !is_oper {
        new_pos.cnum = engine::jump_target(ctx, &delim);
    }

    // this is an exclusive motion, [%
    if !down && exclusive {
        normal("o");
        let cur = ctx.cursor().unwrap_or(new_pos);
        let pl = ctx.lines.get1(cur.lnum).unwrap_or("");
        let ppl = ctx.lines.get1(cur.lnum.saturating_sub(1)).unwrap_or("");
        let p = pos_prev(pl, ppl, cur);
        set_cursor(&mut win, ctx, p);
        normal("o");
    }

    // 'selection' exclusive going backwards
    if !down && is_oper && vars.selection == "exclusive" {
        normal("o");
        let cur = ctx.cursor().unwrap_or(new_pos);
        let p = pos_next_eol(ctx, cur);
        set_cursor(&mut win, ctx, p);
        normal("o");
    }

    // 'selection' exclusive going forwards
    if down && is_oper && vars.selection == "exclusive" {
        new_pos = pos_next_eol(ctx, new_pos);
    }

    if !ctx.gopts.motion_keepjumps {
        normal("m`");
    }
    set_cursor(&mut win, ctx, new_pos);

    timer.toc("done");
    true
}

// ---------------------------------------------------------------------------
// z% and Z%
// ---------------------------------------------------------------------------

/// Port of matchup#motion#jump_inside (motion.vim:254).
pub fn jump_inside(ctx: &Ctx, visual: bool) -> bool {
    let vars = read_vars(ctx);
    let force = ctx.mode.strip_prefix("no").unwrap_or("");
    let save_pos = match ctx.cursor() {
        Some(p) => p,
        None => return false,
    };

    ctx.timeout_start(750.0);

    if visual && vars.operator.is_empty() {
        ensure_visual();
    }

    let mut new_pos: Option<Pos> = None;
    for counter in 0..vars.count1 {
        let delim = if counter > 0 {
            let mut o = GetDelimOpts::new(Direction::Next, SideQuery::Open);
            o.at = new_pos;
            engine::get_delim_multi(ctx, &o)
        } else {
            let o = GetDelimOpts::new(Direction::Current, SideQuery::Open);
            match engine::get_delim_multi(ctx, &o) {
                Some(d) => Some(d),
                None => {
                    let o = GetDelimOpts::new(Direction::Next, SideQuery::Open);
                    engine::get_delim_multi(ctx, &o)
                }
            }
        };
        let delim = match delim {
            Some(d) => d,
            None => {
                let mut win = ctx.win.clone();
                set_cursor(&mut win, ctx, save_pos);
                return false;
            }
        };
        let mut np = Pos::new(delim.lnum, delim.cnum + delim.end_offset());
        let line = ctx.lines.get1(np.lnum).unwrap_or("");
        np = pos_next(line, np);
        new_pos = Some(np);
    }

    let mut win = ctx.win.clone();
    set_cursor(&mut win, ctx, save_pos);

    let mut new_pos = match new_pos {
        Some(p) => p,
        None => return false,
    };

    // exclusive motion except when dealing with whitespace
    let is_oper = !vars.operator.is_empty();
    if is_oper {
        select_for_operator(force);
    }
    if is_oper && force != "v" && force != "\x16" {
        while in_whitespace(ctx, new_pos) {
            let line = ctx.lines.get1(new_pos.lnum).unwrap_or("");
            new_pos = pos_next(line, new_pos);
        }
        let pl = ctx.lines.get1(new_pos.lnum).unwrap_or("");
        let ppl = ctx.lines.get1(new_pos.lnum.saturating_sub(1)).unwrap_or("");
        new_pos = pos_prev(pl, ppl, new_pos);
    }

    // jump ahead if inside indent
    if !is_oper && in_indent(ctx, new_pos) {
        let line = ctx.lines.get1(new_pos.lnum).unwrap_or("");
        let indent_len = line
            .chars()
            .take_while(|c| c.is_whitespace())
            .map(|c| c.len_utf8())
            .sum::<usize>();
        new_pos.cnum = 1 + indent_len;
    }

    // 'selection' exclusive (motion only goes forwards)
    if visual && vars.selection == "exclusive" {
        new_pos = pos_next_eol(ctx, new_pos);
    }

    if !ctx.gopts.motion_keepjumps {
        normal("m`");
    }
    set_cursor(&mut win, ctx, new_pos);
    true
}

/// Port of matchup#motion#jump_inside_prev (motion.vim:317).
pub fn jump_inside_prev(ctx: &Ctx, visual: bool) -> bool {
    let vars = read_vars(ctx);
    let save_pos = match ctx.cursor() {
        Some(p) => p,
        None => return false,
    };

    ctx.timeout_start(750.0);

    if visual {
        ensure_visual();
    }

    let mut new_pos: Option<Pos> = None;
    'outer: for _ in 0..vars.count1 {
        let o = GetDelimOpts::new(Direction::Current, SideQuery::Open);
        if let Some(d) = engine::get_delim_multi(ctx, &o) {
            let mut win = ctx.win.clone();
            let pl = ctx.lines.get1(d.lnum).unwrap_or("");
            let ppl = ctx.lines.get1(d.lnum.saturating_sub(1)).unwrap_or("");
            let p = pos_prev(pl, ppl, d.pos());
            set_cursor(&mut win, ctx, p);
        }

        for _tries in 0..2 {
            let o = GetDelimOpts::new(Direction::Prev, SideQuery::Open);
            let delim = match engine::get_delim_multi(ctx, &o) {
                Some(d) => d,
                None => {
                    let mut win = ctx.win.clone();
                    set_cursor(&mut win, ctx, save_pos);
                    return false;
                }
            };
            let mut np = Pos::new(delim.lnum, delim.cnum + delim.end_offset());
            let line = ctx.lines.get1(np.lnum).unwrap_or("");
            np = pos_next(line, np);

            if in_indent(ctx, np) {
                let line = ctx.lines.get1(np.lnum).unwrap_or("");
                let indent_len = line
                    .chars()
                    .take_while(|c| c.is_whitespace())
                    .map(|c| c.len_utf8())
                    .sum::<usize>();
                np.cnum = 1 + indent_len;
            }

            if np.smaller(&save_pos) {
                new_pos = Some(np);
                break 'outer;
            }

            let mut win = ctx.win.clone();
            let p = pos_prev_eol(ctx, delim.pos());
            set_cursor(&mut win, ctx, p);
        }
    }

    let mut win = ctx.win.clone();
    set_cursor(&mut win, ctx, save_pos);

    let mut new_pos = match new_pos {
        Some(p) => p,
        None => return false,
    };

    let is_oper = !vars.operator.is_empty();
    if is_oper && vars.selection == "exclusive" {
        new_pos = pos_next_eol(ctx, new_pos);
    }

    if !ctx.gopts.motion_keepjumps {
        normal("m`");
    }
    set_cursor(&mut win, ctx, new_pos);
    true
}

/// Port of matchup#motion#insert_mode (motion.vim:376).
pub fn insert_mode(ctx: &Ctx) {
    ctx.timeout_start(0.0);
    let mut o = GetDelimOpts::new(Direction::Current, SideQuery::BothAll);
    o.insertmode = true;
    let delim = match engine::get_delim_multi(ctx, &o) {
        Some(d) => d,
        None => return,
    };
    let ml = engine::get_matching(
        ctx,
        &delim,
        &MatchOpts {
            stopline: 0,
            highlighting: false,
        },
    );
    let min_len = if delim.side == crate::words::Side::Mid {
        3
    } else {
        2
    };
    if ml.len() < min_len {
        return;
    }
    let idx = ml.seed_index();
    let target = &ml.delims[ml.next_of(idx)];
    let np = Pos::new(target.lnum, target.cnum + target.end_offset());
    let np = pos_next_eol(ctx, np);
    let mut win = ctx.win.clone();
    set_cursor(&mut win, ctx, np);
}

/// Resolve operator motions directly, with the original count, register and
/// forced motion type still available from Neovim.
pub fn op_motion(ctx: &Ctx, plug: &str) -> bool {
    match plug {
        "matchup-%" => find_matching_pair(ctx, true, true),
        "matchup-g%" => find_matching_pair(ctx, true, false),
        "matchup-]%" => find_unmatched(ctx, true, true, 750.0),
        "matchup-[%" => find_unmatched(ctx, true, false, 750.0),
        "matchup-z%" => jump_inside(ctx, true),
        _ => false,
    }
}
