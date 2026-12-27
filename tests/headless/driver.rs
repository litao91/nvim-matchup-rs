//! A standalone Rust driver loaded into a headless Neovim after startup.
//! Exercise the published module through the same API as a plugin user.

use std::env;

use mlua::{Error, FromLuaMulti, IntoLuaMulti, Lua, ObjectLike, Result, Table};

macro_rules! dict {
    ($n:expr, $($key:literal => $value:expr),* $(,)?) => {{
        let t = $n.lua.create_table()?;
        $(t.set($key, $value)?;)*
        t
    }};
}

macro_rules! check {
    ($cond:expr) => {
        if !$cond {
            return Err(mlua::Error::runtime(format!(
                "{}:{}  {}",
                file!(),
                line!(),
                stringify!($cond)
            )));
        }
    };
    ($actual:expr, $expected:expr) => {{
        let actual = $actual;
        let expected = &($expected);
        if &actual != expected {
            return Err(mlua::Error::runtime(format!(
                "{}:{}  {} returned {actual:?}, expected {expected:?}",
                file!(),
                line!(),
                stringify!($actual)
            )));
        }
    }};
}

#[path = "../../bench/hotpaths.rs"]
mod hotpaths;
mod regression;

struct Editor<'a> {
    lua: &'a Lua,
    vim: Table,
    api: Table,
    m: Table,
    bo: Table,
    wo: Table,
    b: Table,
}

impl<'a> Editor<'a> {
    fn new(lua: &'a Lua) -> Result<Self> {
        let vim: Table = lua.globals().get("vim")?;
        let api: Table = vim.get("api")?;
        let repo = env::var("MRS_ROOT").unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").to_owned());
        let site = match env::var("SITE") {
            Ok(path) => path,
            Err(_) => {
                let data: String = vim.get::<Table>("fn")?.call_function("stdpath", "data")?;
                format!("{data}/site")
            }
        };
        let opt: Table = vim.get("opt")?;
        opt.get::<Table>("runtimepath")?
            .call_method::<()>("prepend", repo.as_str())?;
        for path in [format!("{repo}/after"), site] {
            opt.get::<Table>("runtimepath")?
                .call_method::<()>("append", path)?;
        }
        api.call_function::<()>("nvim_command", "filetype plugin on")?;
        let m = lua.globals().call_function("require", "matchup_rs")?;
        Ok(Self {
            lua,
            bo: vim.get("bo")?,
            wo: vim.get("wo")?,
            b: vim.get("b")?,
            vim,
            api,
            m,
        })
    }

    fn setup(&self, ts: bool, highlight: bool) -> Result<()> {
        self.configure(
            dict!(self, "enable" => ts),
            dict!(self, "enable" => highlight),
        )
    }

    fn configure(&self, treesitter: Table, matchparen: Table) -> Result<()> {
        self.m.call_function(
            "setup",
            dict!(self, "treesitter" => treesitter, "matchparen" => matchparen),
        )
    }

    fn cmd(&self, cmd: &str) -> Result<()> {
        self.api.call_function("nvim_command", cmd)
    }

    fn func<R: FromLuaMulti>(&self, name: &str, args: impl IntoLuaMulti) -> Result<R> {
        self.vim.get::<Table>("fn")?.call_function(name, args)
    }

    fn buffer<S: AsRef<str>>(&self, lines: &[S], ft: &str) -> Result<i64> {
        let buf = self.api.call_function("nvim_create_buf", (true, false))?;
        self.api.call_function::<()>("nvim_set_current_buf", buf)?;
        self.replace(0, -1, lines)?;
        if !ft.is_empty() {
            self.bo.set("filetype", ft)?;
        }
        Ok(buf)
    }

    fn replace<S: AsRef<str>>(&self, start: i64, end: i64, lines: &[S]) -> Result<()> {
        let lines = self
            .lua
            .create_sequence_from(lines.iter().map(AsRef::as_ref))?;
        self.api
            .call_function("nvim_buf_set_lines", (0, start, end, false, lines))
    }

    fn at(&self, line: usize, col: usize) -> Result<()> {
        self.api
            .call_function("nvim_win_set_cursor", (0, [line, col - 1]))
    }

    fn cursor(&self) -> Result<[usize; 2]> {
        self.api.call_function("nvim_win_get_cursor", 0)
    }

    fn keys(&self, keys: &str) -> Result<()> {
        self.api.call_function("nvim_feedkeys", (keys, "x", false))
    }

    fn get(
        &self,
        dir: &str,
        side: &str,
        l: usize,
        c: usize,
        distance: usize,
    ) -> Result<Option<Table>> {
        let opts = dict!(self, "lnum" => l, "cnum" => c, "stopline" => distance);
        self.m.call_function("get_delim", (dir, side, opts))
    }

    fn require(&self, dir: &str, side: &str, l: usize, c: usize, distance: usize) -> Result<Table> {
        self.get(dir, side, l, c, distance)?
            .ok_or_else(|| Error::runtime(format!("missing {dir} {side} delimiter at {l},{c}")))
    }

    fn current(&self, l: usize, c: usize) -> Result<Table> {
        self.require("current", "both_all", l, c, 0)
    }

    fn matches(&self, l: usize, c: usize) -> Result<Table> {
        let result: Table = self.m.call_function("get_matching_at", (l, c, false))?;
        result.get("delims")
    }

    fn matching(&self, l: usize, c: usize, expected: &[(&str, usize, usize)]) -> Result<()> {
        let matches = self.matches(l, c)?;
        check!(matches.raw_len(), expected.len());
        for (i, &(name, line, col)) in expected.iter().enumerate() {
            let d: Table = matches.get(i + 1)?;
            check!(d.get::<String>(1)?, name);
            check!(d.get::<usize>(2)?, line);
            check!(d.get::<usize>(3)?, col);
        }
        Ok(())
    }

    fn surrounding(&self, count: usize, local: bool) -> Result<Option<[usize; 2]>> {
        let result: Option<[Table; 2]> =
            self.m.call_function("get_surrounding_at", (count, local))?;
        result
            .map(|[a, b]| Ok([a.get("lnum")?, b.get("lnum")?]))
            .transpose()
    }

    fn highlight(&self, force: bool) -> Result<()> {
        self.m.call_function("highlight", force)
    }

    fn marks(&self) -> Result<Vec<Table>> {
        let ns: i64 = self
            .api
            .call_function("nvim_create_namespace", "vim-matchup")?;
        self.api.call_function(
            "nvim_buf_get_extmarks",
            (0, ns, 0, -1, dict!(self, "details" => true)),
        )
    }
}

#[mlua::lua_module]
fn headless(lua: &Lua) -> Result<bool> {
    let outcome = Editor::new(lua).and_then(|n| match env::var("MRS_SUITE").as_deref() {
        Ok("bench") => hotpaths::run(&n),
        _ => regression::run(&n),
    });
    if let Err(err) = &outcome {
        eprintln!("FAILED  {err}");
    }
    // Let the Rust module return before Neovim tears down the Lua VM
    // and unloads native modules (in particular, on EXITFREE builds).
    let vim: Table = lua.globals().get("vim")?;
    let command: mlua::Function = vim.get::<Table>("api")?.get("nvim_command")?;
    let finish: mlua::Function = vim.call_function("schedule_wrap", command)?;
    finish.call::<()>(if outcome.is_ok() { "qa!" } else { "cq!" })?;
    Ok(outcome.is_ok())
}
