//! Text objects: i% and a%.
//! Port of autoload/matchup/text_obj.vim.

use nvim_oxi::api;
use nvim_oxi::{Array, Object};

use crate::engine::{self, Ctx, Direction, GetDelimOpts, MatchOpts, SurroundOpts};
use crate::motion::{covers_lines, in_indent, pos_next_eol, set_cursor};
use crate::nvimrs::{literal, normal};
use crate::types::{pos_next, pos_prev, Delim, MatchingList, Pos};
use crate::words::SideQuery;

use crate::SharedState;

/// Port of matchup#util#matchpref: matchpref[&ft][id], read from the
/// setup(opts) configuration (no `g:matchup_matchpref` global).
fn matchpref(ctx: &Ctx, id: &str, default: bool) -> bool {
    let ft: String =
        crate::nvimrs::option_string("filetype", ctx.buf.handle(), 0).unwrap_or_default();
    ctx.gopts
        .matchpref
        .get(&ft)
        .and_then(|m| m.get(id))
        .copied()
        .unwrap_or(default)
}

fn ishtmllike() -> bool {
    let ft: String = crate::nvimrs::option_string("filetype", api::get_current_buf().handle(), 0)
        .unwrap_or_default();
    let first = ft.split('.').next().unwrap_or("");
    matches!(
        first,
        "tidy"
            | "php"
            | "liquid"
            | "haml"
            | "tt2html"
            | "html"
            | "xhtml"
            | "xml"
            | "jsp"
            | "htmldjango"
            | "aspvbs"
            | "rmd"
            | "markdown"
            | "eruby"
            | "vue"
            | "javascriptreact"
            | "typescriptreact"
            | "svelte"
            | "templ"
    )
}

/// Inclusive outer endpoints and the two positions just outside the
/// contents. Delimiters used for navigation may cover only the tag name.
struct TagBounds {
    start: Pos,
    open_end: Pos,
    close_start: Pos,
    end: Pos,
}

enum TagObject {
    Ordinary,
    Complete(TagBounds),
    Incomplete,
}

// On a bracket or inside the closing name, the enclosing pair can be
// just < and >. Resolve the name through the usual engine so nested tags
// and syntax-based exclusions follow the same rules as a % motion.
fn resolve_tag(ctx: &Ctx, open: &Delim, close: &Delim) -> Option<MatchingList> {
    if open.match_ != "<" || close.match_ != ">" {
        return None;
    }
    let line = ctx.lines.get1(open.lnum)?;
    let slash = line.as_bytes().get(open.cnum) == Some(&b'/');
    let mut opts = GetDelimOpts::new(Direction::Current, SideQuery::BothAll);
    opts.at = Some(Pos::new(open.lnum, open.cnum + 1 + usize::from(slash)));
    let seed = engine::get_delim_multi(ctx, &opts)?;
    let list = engine::get_matching(
        ctx,
        &seed,
        &MatchOpts {
            stopline: 0,
            highlighting: false,
        },
    );
    (list.len() >= 2).then_some(list)
}

fn tag_object(ctx: &Ctx, open: &Delim, close: &Delim) -> TagObject {
    let resolved = resolve_tag(ctx, open, close);
    let (open, close) = resolved
        .as_ref()
        .map_or((open, close), |ml| (ml.open(), ml.close()));
    // A virtual end can span unrelated text after a missing or mismatched
    // end tag. Falling back to name-only selection would also leave a '<'.
    if close.match_.is_empty()
        && open.ts.is_some()
        && open.match_.starts_with(char::is_alphabetic)
        && open
            .cnum
            .checked_sub(2)
            .and_then(|i| ctx.lines.get1(open.lnum)?.as_bytes().get(i))
            == Some(&b'<')
    {
        return TagObject::Incomplete;
    }
    paired_tags(ctx, open, close).map_or(TagObject::Ordinary, TagObject::Complete)
}

/// Only whitespace may separate an end tag's name from its final bracket.
fn end_tag_bracket(ctx: &Ctx, row: usize, mut from: usize) -> Option<Pos> {
    for lnum in row..=ctx.lines.total {
        if ctx.cancelled() {
            return None;
        }
        let line = ctx.lines.get1(lnum)?;
        let tail = line
            .get(from..)?
            .trim_start_matches([' ', '\t', '\r', '\x0c']);
        if !tail.is_empty() {
            return tail
                .starts_with('>')
                .then(|| Pos::new(lnum, line.len() - tail.len() + 1));
        }
        from = 0;
    }
    None
}

fn paired_tags(ctx: &Ctx, open: &Delim, close: &Delim) -> Option<TagBounds> {
    let first = ctx.lines.get1(open.lnum)?;
    let last = ctx.lines.get1(close.lnum)?;
    let left = open.cnum.checked_sub(2)?;
    let tag = first.get(left..)?.strip_prefix('<')?;
    let name = tag.split([' ', '\t', '>', '/']).next()?;
    if name.is_empty() {
        return None;
    }
    let start = Pos::new(open.lnum, left + 1);
    if close.match_ == "/>" && open.match_ == name {
        // Keep the attributes as the inner object. Around also needs '<'.
        return Some(TagBounds {
            start,
            open_end: open.end_pos(),
            close_start: close.pos(),
            end: close.end_pos(),
        });
    }
    // Classic captures start at the name and slash, respectively. The
    // HTML Tree-sitter query captures both names without the slash.
    let right = close
        .cnum
        .checked_sub(if close.match_.starts_with('/') { 2 } else { 3 })?;
    let closing = last.get(right..)?.strip_prefix("</")?;
    if !closing.get(..name.len())?.eq_ignore_ascii_case(name) {
        return None;
    }
    let close_start = Pos::new(close.lnum, right + 1);
    let end = end_tag_bracket(ctx, close.lnum, right + 2 + name.len())?;

    // Attribute values may contain '>' or span lines. Only an unquoted
    // bracket before the matching close can end the start tag.
    let mut quote = None;
    for lnum in open.lnum..=close.lnum {
        if ctx.cancelled() {
            return None;
        }
        let line = ctx.lines.get1(lnum)?;
        let from = if lnum == open.lnum {
            left + 1 + name.len()
        } else {
            0
        };
        let to = if lnum == close.lnum {
            right
        } else {
            line.len()
        };
        for (i, b) in line.get(from..to)?.bytes().enumerate() {
            match (quote, b) {
                (Some(q), _) if b == q => quote = None,
                (None, b'"' | b'\'') => quote = Some(b),
                (None, b'<') => return None,
                (None, b'>') => {
                    return Some(TagBounds {
                        start,
                        open_end: Pos::new(lnum, from + i + 1),
                        close_start,
                        end,
                    })
                }
                _ => {}
            }
        }
    }
    None
}

/// Leave the cursor still until Neovim finishes the zero-width operator.
/// Then move to the insertion point before processing any queued keys.
/// Change has already entered Insert mode, so it needs CTRL-O for the move.
fn empty_object(ctx: &Ctx, pos: Pos, operator: &str, visual: bool) {
    if visual {
        return;
    }
    if matches!(operator, "<" | ">") || ctx.mode != "no" {
        crate::nvimrs::cancel_operator();
        return;
    }
    let offset = crate::nvimrs::call_fn_as::<i64>(
        "line2byte",
        &Array::from_iter([Object::from(pos.lnum as i64)]),
    );
    let Some(offset) = offset.filter(|&n| n > 0) else {
        crate::nvimrs::cancel_operator();
        return;
    };
    let byte = offset + pos.cnum as i64 - 1;
    let prefix = if operator == "c" { "\x0f" } else { "" };
    crate::nvimrs::feed_keys(&format!("{prefix}{byte}go"), c"ni");
}

/// Port of matchup#text_obj#delimited (text_obj.vim:10).
pub fn delimited(ctx: &Ctx, is_inner: bool, visual: bool) {
    let v_motion_force = ctx.mode.strip_prefix("no").unwrap_or("");

    use crate::nvimrs::{call_fn_as, call_string, option_string, Scope};
    let count = Scope::Vim.number("count").unwrap_or(0);
    let count1 = count.max(1);
    // v:operator remains set after an operator finishes.
    let operator = if visual {
        String::new()
    } else {
        Scope::Vim.text("operator").unwrap_or_default()
    };
    let save_reg = if operator == "g@" {
        Scope::Vim.text("register").unwrap_or_default()
    } else {
        String::new()
    };
    let selection_opt = option_string("selection", 0, 0).unwrap_or_default();
    let visualmode = if visual || operator == ":" {
        call_string("visualmode", &Array::new()).unwrap_or_default()
    } else {
        String::new()
    };
    let mut win = ctx.win.clone();
    let (sel_start, sel_end) = if visual {
        let mark_pos = |m| -> Pos {
            let values: Array =
                call_fn_as("getpos", &Array::from_iter([literal(m)])).unwrap_or_default();
            let field = |i| {
                values
                    .get(i)
                    .cloned()
                    .and_then(|o| usize::try_from(o).ok())
                    .unwrap_or(0)
            };
            Pos::new(field(1), field(2))
        };
        let start = mark_pos(c"'<");
        let end = mark_pos(c"'>");
        set_cursor(&mut win, ctx, start);
        (start, end)
    } else {
        (Pos::new(0, 0), Pos::new(0, 0))
    };
    let mut forced = if visual { "" } else { v_motion_force };

    // determine if operator is able to act line-wise (for inner)
    let mut linewise_op = ctx.gopts.text_obj_linewise_operators.contains(&operator);
    if operator == "g@" {
        // '^g@\%(,\(.\+\)\)\?' spec against the joined option string
        let spec: String = ctx.gopts.text_obj_linewise_operators.join(",");
        if let Some(rest) = spec.strip_prefix("g@") {
            if rest.is_empty() {
                linewise_op = true;
            } else if let Some(expr) = rest.strip_prefix(',') {
                // arbitrary user-config vimscript expression -> native nvim_eval
                linewise_op = crate::nvimrs::eval_as::<i64>(expr).unwrap_or(0) != 0;
            }
        }
    } else if operator == ":" && ctx.gopts.text_obj_linewise_operators.contains(&visualmode) {
        linewise_op = true;
    }

    ctx.timeout_start(725.0);
    let use_tags = ishtmllike() && !matchpref(ctx, "classic_textobj", false);

    // the [local, try_again] schedule
    let simple = count == 1 || count > ctx.gopts.delim_count_max as i64;
    let schedule: &[(bool, i64)] = if simple {
        if is_inner {
            &[(false, 0), (false, 1), (false, 2), (false, 3)]
        } else {
            &[(false, 0), (false, 1), (false, 2)]
        }
    } else if is_inner {
        &[
            (true, 0),
            (false, 0),
            (true, 1),
            (false, 1),
            (true, 2),
            (false, 2),
        ]
    } else {
        &[(true, 0), (false, 0), (true, 1), (false, 1)]
    };

    let mut l1: usize = 0;
    let mut c1: usize = 0;
    let mut l2: usize = 0;
    let mut c2: usize = 0;
    let mut completed = false;

    for &(local, try_again) in schedule {
        let cnt = (count1 + try_again).max(0) as usize;
        let opts = SurroundOpts {
            local: Some(false),
            stopline: 0,
            check_skip: false,
            highlighting: false,
        };
        let (_, _, ml) = match engine::get_surrounding(ctx, cnt, &opts) {
            Some(r) => r,
            None => {
                if visual {
                    normal("gv");
                } else {
                    crate::nvimrs::cancel_operator();
                }
                return;
            }
        };

        let seed_idx = ml.seed_index();

        let (open, close): (&Delim, &Delim) = if local {
            let cur = ctx.cursor().unwrap_or(sel_start);
            match engine::get_surround_nearest(&ml, seed_idx, cur) {
                Some((pi, ni)) => (&ml.delims[pi], &ml.delims[ni]),
                None => (&ml.delims[seed_idx], ml.close()),
            }
        } else {
            (&ml.delims[seed_idx], ml.close())
        };

        let tag = if use_tags {
            match tag_object(ctx, open, close) {
                TagObject::Complete(tag) => Some(tag),
                TagObject::Incomplete => break,
                TagObject::Ordinary => None,
            }
        } else {
            None
        };
        if ctx.cancelled() {
            break;
        }
        let start = tag.as_ref().map_or(open.pos(), |t| t.start);
        let open_end = tag.as_ref().map_or(open.end_pos(), |t| t.open_end);
        let close_start = tag.as_ref().map_or(close.pos(), |t| t.close_start);
        let line_count = close_start.lnum.saturating_sub(open_end.lnum) + 1;

        // if inner and the selection coincides with open/close, try again
        if visual && is_inner && sel_start == start && sel_end == close_start {
            continue;
        }

        if is_inner {
            let first = pos_next(ctx.lines.get1(open_end.lnum).unwrap_or(""), open_end);
            if first == close_start {
                empty_object(ctx, first, &operator, visual);
                return;
            }
            (l1, c1) = (first.lnum, first.cnum);
            (l2, c2) = (close_start.lnum, close_start.cnum);
            let mut sol = c2 <= 1;
            {
                let line = ctx.lines.get1(l2).unwrap_or("");
                let pline = ctx.lines.get1(l2.saturating_sub(1)).unwrap_or("");
                let p = pos_prev(line, pline, Pos::new(l2, c2));
                l2 = p.lnum;
                c2 = p.cnum;
            }

            // don't select only indent at close
            while l2 > open_end.lnum && in_indent(ctx, Pos::new(l2, c2)) {
                c2 = 1;
                let line = ctx.lines.get1(l2).unwrap_or("");
                let pline = ctx.lines.get1(l2.saturating_sub(1)).unwrap_or("");
                let p = pos_prev(line, pline, Pos::new(l2, c2));
                l2 = p.lnum;
                c2 = p.cnum;
                sol = true;
            }

            // include the line break if we had wrapped around
            if visual && sol {
                c2 = ctx.lines.get1(l2).map(|l| l.len()).unwrap_or(0) + 1;
            }

            if !visual {
                if sol {
                    let line = ctx.lines.get1(l2).unwrap_or("");
                    let p = pos_next(line, Pos::new(l2, c2));
                    l2 = p.lnum;
                    c2 = p.cnum;
                }

                // toggle exclusive: difference between di% and dvi%
                let mut inclusive = !sol && Pos::new(l1, c1) <= Pos::new(l2, c2);
                if forced == "v" {
                    inclusive = !inclusive;
                }

                // sometimes operate in visual line motion (re-purpose force)
                if v_motion_force.is_empty() && c2 <= 1 && line_count > 1 && !inclusive {
                    l2 -= 1;
                    if c1 <= 1 || in_indent(ctx, Pos::new(l1, c1.saturating_sub(1))) {
                        forced = "V";
                        inclusive = true;
                    } else {
                        // end_adjusted
                        c2 = ctx.lines.get1(l2).map(|l| l.len()).unwrap_or(0) + 1;
                        if c2 > 1 {
                            c2 -= 1;
                            inclusive = true;
                        }
                    }
                }

                if !inclusive {
                    let line = ctx.lines.get1(l2).unwrap_or("");
                    let pline = ctx.lines.get1(l2.saturating_sub(1)).unwrap_or("");
                    let p = pos_prev(line, pline, Pos::new(l2, c2));
                    l2 = p.lnum;
                    c2 = p.cnum;
                }
            }

            // line-wise special case
            if tag.is_none() && line_count > 2 && linewise_op && close.match_.len() > 1 {
                if c1 != 1 {
                    l1 += 1;
                    c1 = 1;
                }
                l2 = close.lnum - 1;
                c2 = ctx.lines.get1(l2).map(|l| l.len()).unwrap_or(0) + 1;
            }

            if Pos::new(l2, c2) < Pos::new(l1, c1) {
                empty_object(ctx, Pos::new(l1, c1), &operator, visual);
                return;
            }
        } else {
            let end = if let Some(tag) = tag {
                tag.end
            } else if close.match_.is_empty() {
                // Tree-sitter reports an exclusive scope end. Do not consume
                // the next character when converting to a Visual selection.
                let line = ctx.lines.get1(close.lnum).unwrap_or("");
                let prev = ctx.lines.get1(close.lnum.saturating_sub(1)).unwrap_or("");
                pos_prev(line, prev, close.pos())
            } else {
                close.end_pos()
            };
            (l1, c1) = (start.lnum, start.cnum);
            (l2, c2) = (end.lnum, end.cnum);

            if !visual
                && operator == "d"
                && forced.is_empty()
                && covers_lines(ctx, Pos::new(l1, c1), Pos::new(l2, c2))
            {
                forced = "V";
            }
        }

        // in visual line mode, force new selection to not be smaller
        if visual && visualmode == "V" && (l1 > sel_start.lnum || l2 < sel_end.lnum) {
            continue;
        }

        // in other visual modes, try again if we didn't reach a bigger range
        if visual
            && visualmode != "V"
            && sel_start != sel_end
            && ((sel_start == Pos::new(l1, c1) && sel_end == Pos::new(l2, c2))
                || Pos::new(l1, c1).larger(&sel_start)
                || sel_end.larger(&Pos::new(l2, c2)))
        {
            continue;
        }

        completed = true;
        break;
    }

    if !completed {
        if visual {
            normal("gv");
        } else {
            crate::nvimrs::cancel_operator();
        }
        return;
    }

    // set the proper visual mode for this selection
    let select_mode = if operator == ":" {
        visualmode.as_str()
    } else if !forced.is_empty() {
        forced
    } else {
        "v"
    };

    if select_mode != "V" && selection_opt == "exclusive" {
        let p = pos_next_eol(ctx, Pos::new(l2, c2));
        l2 = p.lnum;
        c2 = p.cnum;
    }

    // apply selection
    normal(select_mode);
    normal("o");
    set_cursor(&mut win, ctx, Pos::new(l1, c1));
    normal("o");
    set_cursor(&mut win, ctx, Pos::new(l2, c2));
    if operator == "g@" && !save_reg.is_empty() {
        normal(&format!("\"{save_reg}"));
    }
}

// ---------------------------------------------------------------------------
// keymaps
// ---------------------------------------------------------------------------

pub(crate) fn select(state: &SharedState, inner: bool, visual: bool) {
    crate::guard("textobj", || {
        let applied = crate::with_ctx(state, |ctx| {
            // Record '< and '> before delimited re-enters Visual mode.
            if visual {
                normal("\x1b");
            }
            delimited(ctx, inner, visual);
        });
        if applied.is_none() && !visual {
            crate::nvimrs::cancel_operator();
        }
    });
}
