//! Native classic and Tree-sitter delimiter matching for Neovim.
//!
//! The `matchup_rs` module provides the following entry points.
//!
//! - `setup(opts)` registers event handlers, keymaps and commands.
//! - `get_delim(dir, side, opts)` finds a delimiter.
//! - `get_matching_at(lnum, cnum)` returns the matching list at a position.
//! - `get_surrounding_at(count, local)` finds an enclosing pair.
//! - `highlight(force)` and `clear()` control highlighting.
//! - `reload()` resets caches and `show_times()` displays timings.

use std::rc::Rc;

use mlua::{Lua, Result, Table};
use nvim_oxi::api;

pub mod engine;
pub mod ftplugin;
mod keymaps;
mod lines;
mod lua;
pub mod matchparen;
pub mod motion;
pub mod nvimrs;
mod setup;
pub mod skip;
pub mod state;
pub mod textobj;
pub mod treesitter;
mod types;
pub mod vimregex;
pub mod words;

use engine::{Ctx, Direction};
use state::State;
use words::SideQuery;

type SharedState = Rc<State>;

/// Run a Lua-callback body, converting panics into nil results + error
/// messages instead of aborting nvim.
pub(crate) fn guard<R: Default>(name: &str, f: impl FnOnce() -> R) -> R {
    // SAFETY: single-threaded use; on panic the unwind drops all RefCell
    // guards normally, so no borrow state is poisoned.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(e) => {
            let msg = e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "unknown panic".to_string());
            api::err_writeln(&format!("matchup_rs: panic in {name}: {msg}"));
            R::default()
        }
    }
}

fn parse_direction(s: &str) -> Option<Direction> {
    match s {
        "next" => Some(Direction::Next),
        "prev" => Some(Direction::Prev),
        "current" => Some(Direction::Current),
        _ => None,
    }
}

fn parse_side(s: &str) -> Option<SideQuery> {
    match s {
        "open" => Some(SideQuery::Open),
        "mid" => Some(SideQuery::Mid),
        "close" => Some(SideQuery::Close),
        "both" => Some(SideQuery::Both),
        "both_all" => Some(SideQuery::BothAll),
        "open_mid" => Some(SideQuery::OpenMid),
        "all" | "delim_all" | "delim_tex" => Some(SideQuery::BothAll),
        _ => None,
    }
}

/// Run `f` with a context for the current buffer/window.
pub(crate) fn with_ctx<R>(state: &SharedState, f: impl FnOnce(&Ctx) -> R) -> Option<R> {
    let buf = api::get_current_buf();
    let win = api::get_current_win();
    let gopts = state.gopts();
    // Large-file guard: skip matchup entirely for oversized buffers (all ops
    // then no-op). Checked before ensure_buf so we don't even compile patterns.
    let lines = lines::Lines::snapshot(state, &buf)?;
    if gopts.max_lines > 0 && lines.total > gopts.max_lines {
        return None;
    }
    let ctx = Ctx::new(state, buf, win, &gopts, lines);
    let result = f(&ctx);
    (!ctx.stale()).then_some(result)
}

/// Run a motion; if it made no progress while an operator is pending, feed
/// <esc> so vim does not hang waiting for a motion. Shared by the exported Lua
/// motion functions and the native keymap callbacks registered in
/// `keymaps::setup`.
pub(crate) fn run_motion(state: &SharedState, name: &str, f: impl Fn(&Ctx) -> bool) {
    guard(name, || {
        if !with_ctx(state, f).unwrap_or(false) {
            nvimrs::cancel_operator();
        }
    });
}

/// Format and echo the perf timings (shared by the `show_times` export and the
/// `:MatchupShowTimes` command callback).
fn emit_times(state: &State) {
    let times = state.perf.times.borrow();
    let mut entries: Vec<_> = times.iter().collect();
    entries.sort_unstable_by_key(|&(key, _)| *key);
    let mut out = String::from("matchup-rs times (emavg / last / max):\n");
    for ((context, phase), e) in entries {
        out.push_str(&format!(
            "  {:<40} {:>8.3}ms {:>8.3}ms {:>8.3}ms\n",
            format!("{context}#{phase}"),
            e.emavg * 1000.0,
            e.last * 1000.0,
            e.maximum * 1000.0
        ));
    }
    drop(times);
    crate::lua::echo(state, &out);
}

#[mlua::lua_module]
fn matchup_rs(lua: &Lua) -> Result<Table> {
    nvim_oxi::arena_init();
    let state = Rc::new(State::new());
    lua::module(lua, &state)
}
