//! Register native Rust handlers once per module. mlua passes borrowed event
//! tables to the few handlers that need them. The common CursorMoved and
//! TextChanged paths discard the argument without copying it into a Dictionary.

use std::rc::Rc;

use mlua::{FromLuaMulti, Lua, ObjectLike, Result, Table};
use nvim_oxi::api::Buffer;

use crate::{ftplugin, guard, keymaps, matchparen, SharedState};

pub(crate) fn configure(lua: &Lua, state: &SharedState) -> Result<()> {
    if !state.is_activated() {
        let api = &state.runtime.get().expect("initialized plugin").api;
        Host { lua, api, state }.activate()?;
        state.set_activated();
    }
    // FileType may have fired before setup, and a new configuration can
    // change per-filetype preferences even if the buffer has not changed.
    ftplugin::apply_current(state);
    keymaps::setup(lua, state)
}

struct Host<'a> {
    lua: &'a Lua,
    api: &'a Table,
    state: &'a SharedState,
}

impl Host<'_> {
    fn group(&self, name: &str) -> Result<i64> {
        let opts = self.lua.create_table()?;
        opts.set("clear", true)?;
        self.api.call_function("nvim_create_augroup", (name, opts))
    }

    fn on<A: FromLuaMulti + 'static>(
        &self,
        group: i64,
        events: &[&str],
        pattern: &str,
        handler: fn(&SharedState, A),
    ) -> Result<()> {
        let state = Rc::clone(self.state);
        let callback = self.lua.create_function(move |_, event: A| {
            guard("autocmd", || handler(&state, event));
            Ok(())
        })?;
        let opts = self.lua.create_table()?;
        opts.set("group", group)?;
        opts.set("pattern", pattern)?;
        opts.set("callback", callback)?;
        let events = self.lua.create_sequence_from(events.iter().copied())?;
        self.api
            .call_function("nvim_create_autocmd", (events, opts))
    }

    fn command(&self, name: &'static str, desc: &str, handler: fn(&SharedState)) -> Result<()> {
        let state = Rc::clone(self.state);
        let callback = self.lua.create_function(move |_, ()| {
            guard(name, || handler(&state));
            Ok(())
        })?;
        let opts = self.lua.create_table()?;
        opts.set("desc", desc)?;
        opts.set("force", true)?;
        self.api
            .call_function("nvim_create_user_command", (name, callback, opts))
    }

    fn activate(&self) -> Result<()> {
        // Leave existing user-defined highlights alone.
        for (name, target) in [
            ("MatchParenCur", "MatchParen"),
            ("MatchWord", "MatchParen"),
            ("MatchBackground", "ColorColumn"),
        ] {
            let opts = self.lua.create_table()?;
            opts.set("default", true)?;
            opts.set("link", target)?;
            self.api
                .call_function::<()>("nvim_set_hl", (0, name, opts))?;
        }
        // Prevent the runtime plugins from adding a second set of mappings
        // and highlights. Only the bundled matchit defaults are taken over.
        self.api
            .call_function::<()>("nvim_set_var", ("loaded_matchit", 1))?;
        self.api
            .call_function::<()>("nvim_set_var", ("loaded_matchparen", 1))?;
        self.group("matchparen")?;
        self.command("NoMatchParen", "Disable matchup highlighting", |s| {
            s.set_matchparen_enabled(false);
            matchparen::reset(s);
        })?;
        self.command("DoMatchParen", "Enable matchup highlighting", |s| {
            s.set_matchparen_enabled(true);
            matchparen::clear(s);
            matchparen::highlight(s, true, false);
        })?;
        self.command("MatchupReload", "Reload matchup per-buffer state", |s| {
            s.reload();
            matchparen::highlight(s, true, false);
        })?;
        self.command("MatchupShowTimes", "Show matchup perf timings", |s| {
            crate::emit_times(s)
        })?;

        let ft = self.group("matchup_ftplugin")?;
        self.on(ft, &["FileType", "BufEnter"], "*", |s, event: Table| {
            let Ok(buf) = event.raw_get::<i32>("buf") else {
                return;
            };
            if event
                .raw_get::<String>("event")
                .is_ok_and(|e| e == "FileType")
                || !s.ft_config.borrow().contains_key(&buf)
            {
                ftplugin::apply(s, &Buffer::from(buf));
            }
        })?;

        let group = self.group("matchup_matchparen")?;
        self.on(
            group,
            &[
                "CursorMoved",
                "CursorMovedI",
                "TextChanged",
                "TextChangedI",
                "TextChangedP",
            ],
            "*",
            |s, ()| matchparen::highlight_deferred(s),
        )?;
        self.on(group, &["WinEnter", "InsertLeave"], "*", |s, ()| {
            matchparen::highlight(s, true, false)
        })?;
        self.on(group, &["InsertEnter", "InsertChange"], "*", |s, ()| {
            matchparen::highlight(s, true, true)
        })?;
        self.on(
            group,
            &["WinScrolled", "WinResized", "VimResized"],
            "*",
            |s, ()| {
                matchparen::refresh_viewport(s);
            },
        )?;
        self.on(group, &["OptionSet"], "signcolumn", |s, ()| {
            matchparen::highlight(s, true, false)
        })?;
        self.on(group, &["WinLeave", "BufLeave"], "*", |s, ()| {
            matchparen::clear(s)
        })?;
        self.on(group, &["WinClosed"], "*", |s, event: Table| {
            if let Ok(win) = event.raw_get::<i32>("match") {
                matchparen::release_window(s, win);
            }
        })?;
        self.on(
            group,
            &["BufUnload", "BufDelete", "BufWipeout"],
            "*",
            |s, event: Table| {
                if let Ok(buf) = event.raw_get::<i32>("buf") {
                    s.drop_buf(buf);
                }
            },
        )
    }
}
