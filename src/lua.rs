//! Native Rust module bindings. Read only the requested option fields and
//! construct the result in the host interpreter, without intermediate
//! Neovim object trees or per-call Lua source generation.

use std::rc::Rc;

use mlua::{
    ffi, FromLuaMulti, Function, IntoLua, IntoLuaMulti, Lua, ObjectLike, Result, Table, Value,
};

use crate::{
    engine::{self, GetDelimOpts, MatchOpts, SurroundOpts},
    ftplugin, matchparen, motion, nvimrs, run_motion, setup, skip,
    state::{as_flag, GOpts, State},
    textobj,
    types::{Delim, MatchingList, Pos},
    with_ctx, Direction, SharedState, SideQuery,
};

pub(crate) struct Runtime {
    pub lua: mlua::WeakLua,
    pub api: Table,
    pub namespace: u32,
    pub funcs: Table,
    pub show: Function,
    pub fade: Function,
    pub repeat: Table,
}

/// Push a single string on the live Lua stack. Lua copies the bytes, including
/// embedded NULs, before the borrowed string goes out of scope.
unsafe fn string(lua: *mut ffi::lua_State, s: &str) {
    unsafe { ffi::lua_pushlstring(lua, s.as_ptr().cast(), s.len()) };
}

impl IntoLua for Delim {
    fn into_lua(self, host: &Lua) -> Result<Value> {
        // SAFETY: exec_raw provides a protected Lua callback frame. Each rawset consumes
        // the key and value above our new table, leaving only the table.
        unsafe {
            host.exec_raw((), |lua| {
                ffi::lua_createtable(lua, 0, 8);
                for (key, value) in [
                    ("lnum", self.lnum),
                    ("cnum", self.cnum),
                    ("set", self.set),
                    ("word_id", self.word_id),
                    ("match_index", self.match_index),
                ] {
                    string(lua, key);
                    // Preserve negative Tree-sitter set and sentinel IDs.
                    ffi::lua_pushinteger(lua, value as ffi::lua_Integer);
                    ffi::lua_rawset(lua, -3);
                }
                for (key, value) in [
                    ("match", self.match_.as_str()),
                    ("side", self.side.as_str()),
                ] {
                    string(lua, key);
                    string(lua, value);
                    ffi::lua_rawset(lua, -3);
                }
                string(lua, "skip");
                ffi::lua_pushboolean(lua, self.skip.into());
                ffi::lua_rawset(lua, -3);
            })
        }
    }
}

impl IntoLua for MatchingList {
    fn into_lua(self, host: &Lua) -> Result<Value> {
        // SAFETY: the caller supplies a live stack. rawseti consumes one
        // value from above its table. At most five additional stack slots
        // are live, independent of the number of delimiters.
        unsafe {
            host.exec_raw((), |lua| {
                ffi::lua_createtable(lua, 0, 2);
                string(lua, "seed_index");
                ffi::lua_pushinteger(lua, self.seed_index() as ffi::lua_Integer);
                ffi::lua_rawset(lua, -3);
                string(lua, "delims");
                ffi::lua_createtable(lua, self.len() as i32, 0);
                for (i, d) in self.delims.iter().enumerate() {
                    ffi::lua_createtable(lua, 5, 0);
                    string(lua, &d.match_);
                    ffi::lua_rawseti(lua, -2, 1);
                    ffi::lua_pushinteger(lua, d.lnum as ffi::lua_Integer);
                    ffi::lua_rawseti(lua, -2, 2);
                    ffi::lua_pushinteger(lua, d.cnum as ffi::lua_Integer);
                    ffi::lua_rawseti(lua, -2, 3);
                    string(lua, d.side.as_str());
                    ffi::lua_rawseti(lua, -2, 4);
                    ffi::lua_pushinteger(lua, d.match_index as ffi::lua_Integer);
                    ffi::lua_rawseti(lua, -2, 5);
                    ffi::lua_rawseti(lua, -2, (i + 1) as ffi::lua_Integer);
                }
                ffi::lua_rawset(lua, -3);
            })
        }
    }
}

/// A completion window can only be visible when cmp is already loaded.
pub(crate) fn cmp_visible(state: &State) -> bool {
    let get = || -> Option<bool> {
        let lua = state.runtime.get()?.lua.try_upgrade()?;
        let loaded: Table = lua.named_registry_value("_LOADED").ok()?;
        let cmp: Option<Table> = loaded.raw_get("cmp").ok()?;
        let visible: Function = cmp?.get("visible").ok()?;
        visible.call(()).ok()
    };
    get().unwrap_or(false)
}

pub(crate) fn echo(state: &State, text: &str) {
    if let Some(rt) = state.runtime.get() {
        if let Ok(opts) = rt.lua.upgrade().create_table() {
            let _ = rt
                .api
                .call_function::<()>("nvim_echo", ([[text]], true, opts));
        }
    }
}

pub(crate) fn user_event(state: &State, name: &str) {
    if let Some(rt) = state.runtime.get() {
        if let Ok(opts) = rt.lua.upgrade().create_table() {
            let _ = opts.set("pattern", name);
            let _ = opts.set("modeline", false);
            let _ = rt
                .api
                .call_function::<()>("nvim_exec_autocmds", ("User", opts));
        }
    }
}

fn position(line: i64, column: i64) -> Pos {
    Pos::new(line.max(1) as usize, column.max(1) as usize)
}

fn opts_for_each(t: &Table, mut apply: impl FnMut(&[u8], Value)) {
    let _ = t.for_each(|k: Value, v: Value| {
        if let Value::String(k) = k {
            apply(k.as_bytes().as_ref(), v);
        }
        Ok(())
    });
}

fn lookup(state: &SharedState, dir: &str, side: &str, opts: Option<Table>) -> Option<Delim> {
    let direction = crate::parse_direction(dir)?;
    let side = crate::parse_side(side).unwrap_or(SideQuery::BothAll);
    let mut o = GetDelimOpts::new(direction, side);
    if let Some(t) = opts {
        // One raw traversal skips missing values without a string lookup per
        // option. Don't evaluate __index or walk unrelated nested tables.
        let (mut line, mut col) = (None, None);
        opts_for_each(&t, |key, v| match key {
            b"lnum" => line = v.as_integer(),
            b"cnum" => col = v.as_integer(),
            b"insertmode" => o.insertmode = as_flag(v).unwrap_or(false),
            b"highlighting" => o.highlighting = as_flag(v).unwrap_or(false),
            b"check_skip" => o.check_skip = as_flag(v),
            b"stopline" => o.stopline = v.as_integer().unwrap_or(0).max(0) as usize,
            _ => {}
        });
        if let (Some(l), Some(c)) = (line, col) {
            o.at = Some(position(l, c));
        }
    }
    with_ctx(state, |ctx| engine::get_delim_multi(ctx, &o))?
}

fn buffer_config(lua: &Lua, s: &State) -> Result<Table> {
    let h = nvim_oxi::api::get_current_buf().handle();
    let ft = s.ft_config(h);
    let mp = nvimrs::option_string("matchpairs", h, 0).unwrap_or_default();
    let ic = nvimrs::Scope::Buffer(h)
        .number("match_ignorecase")
        .map(|v| v.to_string())
        .unwrap_or_default();
    let enabled = ft
        .matchparen_enabled
        .map(|b| if b { "1" } else { "0" })
        .unwrap_or_default();
    let t = lua.create_table_with_capacity(0, 7)?;
    t.raw_set("match_words", ft.words(h).as_ref())?;
    t.raw_set("match_skip", ft.skip(h).as_ref())?;
    t.raw_set("matchpairs", mp)?;
    t.raw_set("ignorecase", ic)?;
    t.raw_set("nomatchpairs", ft.nomatchpairs)?;
    t.raw_set("matchparen_enabled", enabled)?;
    if let Some(pairs) = &ft.midmap {
        t.raw_set(
            "midmap",
            lua.create_sequence_from(pairs.iter().map(|(a, b)| [a.as_str(), b.as_str()]))?,
        )?;
    }
    Ok(t)
}

struct Module<'a> {
    lua: &'a Lua,
    state: &'a SharedState,
    exports: Table,
}

impl Module<'_> {
    fn bind<A: FromLuaMulti + 'static, R: IntoLuaMulti + 'static>(
        &self,
        name: &'static str,
        f: fn(&Lua, &SharedState, A) -> Result<R>,
    ) -> Result<()> {
        let state = Rc::clone(self.state);
        let cb = self
            .lua
            .create_function(move |lua, args| f(lua, &state, args))?;
        self.exports.raw_set(name, cb)
    }

    fn command(&self, name: &'static str, f: fn(&SharedState)) -> Result<()> {
        let state = Rc::clone(self.state);
        let cb = self.lua.create_function(move |_, ()| {
            f(&state);
            Ok(())
        })?;
        self.exports.raw_set(name, cb)
    }

    /// State stores the timers, so they must not hold a strong reference
    /// back to the state after a module reload.
    fn timer(&self, name: &'static str, f: fn(&SharedState, i64)) -> Result<Function> {
        let weak = Rc::downgrade(self.state);
        let cb = self.lua.create_function(move |_, tid| {
            if let Some(state) = weak.upgrade() {
                f(&state, tid);
            }
            Ok(())
        })?;
        self.exports.raw_set(name, &cb)?;
        Ok(cb)
    }
}

pub(crate) fn module(lua: &Lua, state: &SharedState) -> Result<Table> {
    let m = Module {
        lua,
        state,
        exports: lua.create_table_with_capacity(0, 30)?,
    };
    let vim: Table = lua.globals().get("vim")?;
    let funcs = vim.get("fn")?;
    nvimrs::initialize(&funcs)?;
    let repeat = lua.create_table()?;
    repeat.set("repeat", -1)?;
    let api: Table = vim.get("api")?;
    let runtime = Runtime {
        lua: lua.weak(),
        namespace: api.call_function("nvim_create_namespace", "vim-matchup")?,
        api,
        funcs,
        show: m.timer("timer_callback", matchparen::timer_callback)?,
        fade: m.timer("fade_timer_callback", matchparen::fade_timer_callback)?,
        repeat,
    };
    let _ = state.runtime.set(runtime);

    m.exports.set("version", env!("CARGO_PKG_VERSION"))?;
    m.bind("setup", |lua, s, opts: Option<Table>| {
        let g = GOpts::from_opts(opts.as_ref());
        matchparen::reset(s);
        s.set_gopts(g);
        setup::configure(lua, s)
    })?;

    type LookupArgs = (String, String, Option<Table>);
    m.bind("get_delim", |_, s, (dir, side, opts): LookupArgs| {
        Ok(lookup(s, &dir, &side, opts))
    })?;
    m.bind(
        "get_matching_at",
        |_, s, (l, c, h): (i64, i64, Option<bool>)| {
            Ok(with_ctx(s, |ctx| {
                let mut o = GetDelimOpts::new(Direction::Current, SideQuery::BothAll);
                o.at = Some(position(l, c));
                o.highlighting = h.unwrap_or(false);
                let seed = engine::get_delim_multi(ctx, &o)?;
                Some(engine::get_matching(
                    ctx,
                    &seed,
                    &MatchOpts {
                        stopline: 0,
                        highlighting: o.highlighting,
                    },
                ))
            })
            .flatten())
        },
    )?;
    m.bind(
        "get_surrounding_at",
        |_, s, (count, local): (Option<i64>, Option<bool>)| {
            Ok(with_ctx(s, |ctx| {
                let opts = SurroundOpts {
                    local,
                    ..Default::default()
                };
                let (open, close, _) =
                    engine::get_surrounding(ctx, count.unwrap_or(1).max(0) as usize, &opts)?;
                Some([open, close])
            })
            .flatten())
        },
    )?;

    m.bind("highlight", |_, s, force: Option<bool>| {
        matchparen::highlight(s, force.unwrap_or(false), false);
        Ok(())
    })?;
    m.command("highlight_deferred", matchparen::highlight_deferred)?;
    m.command("update", |s| matchparen::highlight(s, true, false))?;
    m.command("update_insert", |s| matchparen::highlight(s, true, true))?;
    m.command("clear", |s| matchparen::clear(s))?;
    m.command("reload", |s| s.reload())?;
    m.command("show_times", |s| crate::emit_times(s))?;
    m.command("apply_ftplugin", ftplugin::apply_current)?;
    m.bind("drop_buf", |_, s, buf: i32| {
        s.drop_buf(buf);
        Ok(())
    })?;
    m.bind("set_matchparen_enabled", |_, s, on: bool| {
        s.set_matchparen_enabled(on);
        if !on {
            matchparen::reset(s);
        }
        Ok(())
    })?;
    m.bind("disable_matchparen", |_, s, buf: Option<i32>| {
        let buf = buf.unwrap_or_else(|| nvim_oxi::api::get_current_buf().handle());
        s.set_ft_matchparen_enabled(buf, Some(false));
        matchparen::clear(s);
        Ok(())
    })?;
    m.bind("enable_matchparen", |_, s, buf: Option<i32>| {
        let buf = buf.unwrap_or_else(|| nvim_oxi::api::get_current_buf().handle());
        s.set_ft_matchparen_enabled(buf, None);
        Ok(())
    })?;
    m.bind(
        "matchpref",
        |_, s, (ft, id, default): (String, String, bool)| {
            Ok(s.gopts()
                .matchpref
                .get(&ft)
                .and_then(|m| m.get(&id))
                .copied()
                .unwrap_or(default))
        },
    )?;
    m.bind("buffer_config", |lua, s, ()| buffer_config(lua, s))?;
    m.bind("eff_pos", |_, s, ()| {
        let (l, c) = s.eff_pos();
        Ok([l, c])
    })?;
    m.bind(
        "effective",
        |_, s, (name, arg, end): (String, Value, Option<Value>)| {
            skip::effective(s, &name, arg, end)
        },
    )?;
    // Retain the old callback exports for callers with custom statuslines.
    m.command("scroll_callback", matchparen::refresh_viewport)?;
    m.bind("scroll_update", |_, s, ()| {
        matchparen::refresh_viewport(s);
        Ok("")
    })?;

    m.bind("motion_matching", |_, s, (visual, down): (i64, i64)| {
        run_motion(s, "motion_matching", |ctx| {
            motion::find_matching_pair(ctx, visual != 0, down != 0)
        });
        Ok(())
    })?;
    m.bind("motion_unmatched", |_, s, (visual, down): (i64, i64)| {
        run_motion(s, "motion_unmatched", |ctx| {
            motion::find_unmatched(ctx, visual != 0, down != 0, 750.0)
        });
        Ok(())
    })?;
    m.bind("motion_jump_inside", |_, s, visual: i64| {
        run_motion(s, "motion_jump_inside", |ctx| {
            motion::jump_inside(ctx, visual != 0)
        });
        Ok(())
    })?;
    m.bind("motion_jump_inside_prev", |_, s, visual: i64| {
        run_motion(s, "motion_jump_inside_prev", |ctx| {
            motion::jump_inside_prev(ctx, visual != 0)
        });
        Ok(())
    })?;
    m.command("motion_insert", |s| {
        with_ctx(s, motion::insert_mode);
    })?;
    m.bind("op_motion", |_, s, plug: String| {
        run_motion(s, "op_motion", |ctx| motion::op_motion(ctx, &plug));
        Ok(())
    })?;
    m.bind("textobj", |_, s, (inner, visual): (i64, i64)| {
        with_ctx(s, |ctx| textobj::delimited(ctx, inner != 0, visual != 0));
        Ok(())
    })?;
    Ok(m.exports)
}
