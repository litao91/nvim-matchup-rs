//! Register global mappings from Rust and retain the callback identities.
//! A local override can shadow a global map. Looking up globals explicitly
//! keeps both the override and any replacement made after setup intact.

use std::{collections::HashMap, rc::Rc};

use mlua::{Function, Lua, ObjectLike, Result, Table};

use crate::{motion, run_motion, textobj, SharedState};

struct Installed {
    callback: Function,
    matchit: Option<String>,
}

#[derive(Default)]
pub(crate) struct Keymaps {
    enabled: (bool, bool),
    installed: HashMap<(&'static str, String), Installed>,
}

impl Keymaps {
    /// Undo exactly the mapping we installed. A replacement may even have
    /// the same description, so compare the actual callback identity.
    fn remove(
        &mut self,
        lua: &Lua,
        api: &Table,
        mode: &'static str,
        lhs: &str,
        existing: Option<&Table>,
    ) -> Result<()> {
        let Some(owned) = self.installed.remove(&(mode, lhs.to_owned())) else {
            return Ok(());
        };
        let actual = existing.and_then(|m| m.raw_get::<Function>("callback").ok());
        if actual.as_ref() != Some(&owned.callback) {
            return Ok(());
        }
        if let Some(rhs) = owned.matchit {
            let opts = lua.create_table()?;
            opts.set("silent", true)?;
            api.call_function("nvim_set_keymap", (mode, lhs, rhs, opts))
        } else {
            api.call_function("nvim_del_keymap", (mode, lhs))
        }
    }
}

#[derive(Clone, Copy)]
enum Action {
    Matching(bool),
    Unmatched(bool),
    Inside,
    Previous,
    Insert,
    TextObject(bool),
}

impl Action {
    fn description(self) -> &'static str {
        match self {
            Self::Matching(_) => "matchup: to matching delimiter",
            Self::Unmatched(_) => "matchup: to unmatched delimiter",
            Self::Inside => "matchup: inside next block",
            Self::Previous => "matchup: inside previous block",
            Self::Insert => "matchup: to match (insert mode)",
            Self::TextObject(_) => "matchup: select delimited text",
        }
    }

    fn callback(self, lua: &Lua, state: &SharedState, mode: &'static str) -> Result<Function> {
        let weak = Rc::downgrade(state);
        lua.create_function(move |_, ()| {
            if let Some(state) = weak.upgrade() {
                self.run(&state, mode);
            }
            Ok(())
        })
    }

    fn run(self, state: &SharedState, mode: &str) {
        // Operator-pending motions select the range after finding a target.
        let select = mode != "n";
        match self {
            Self::Matching(down) => run_motion(state, "motion_matching", |ctx| {
                motion::find_matching_pair(ctx, select, down)
            }),
            Self::Unmatched(down) => run_motion(state, "motion_unmatched", |ctx| {
                motion::find_unmatched(ctx, select, down, 750.0)
            }),
            Self::Inside => run_motion(state, "motion_jump_inside", |ctx| {
                motion::jump_inside(ctx, select)
            }),
            Self::Previous => run_motion(state, "motion_jump_inside_prev", |ctx| {
                motion::jump_inside_prev(ctx, false)
            }),
            Self::Insert => crate::guard("motion_insert", || {
                crate::with_ctx(state, motion::insert_mode);
            }),
            Self::TextObject(inner) => textobj::select(state, inner, mode == "x"),
        }
    }
}

const KEYS: &[(&str, &str, Option<&str>, Action)] = &[
    ("nxo", "%", Some("%"), Action::Matching(true)),
    ("nxo", "g%", Some("g%"), Action::Matching(false)),
    ("nxo", "[%", Some("[%"), Action::Unmatched(false)),
    ("nxo", "]%", Some("]%"), Action::Unmatched(true)),
    ("nxo", "z%", Some("z%"), Action::Inside),
    ("n", "Z%", None, Action::Previous),
    ("i", "c_g%", Some("<C-G>%"), Action::Insert),
    ("xo", "i%", Some("i%"), Action::TextObject(true)),
    ("xo", "a%", Some("a%"), Action::TextObject(false)),
];

/// Recognize only stock matchit defaults. An intentional user binding to
/// a different Matchit action should be treated like any other custom map.
fn bundled(mode: &str, key: &str, rhs: &str) -> bool {
    let kind = match mode {
        "n" => "Normal",
        "o" => "Operation",
        "x" => "Visual",
        _ => return false,
    };
    let action = match key {
        "%" => "Forward",
        "g%" => "Backward",
        "[%" => "MultiBackward",
        "]%" => "MultiForward",
        "a%" if mode == "x" => "TextObject",
        _ => return false,
    };
    rhs == format!("<Plug>(Matchit{kind}{action})")
}

pub(crate) fn setup(lua: &Lua, state: &SharedState) -> Result<()> {
    let g = state.gopts();
    let enabled = (
        g.mappings_enabled && g.motion_enabled,
        g.mappings_enabled && g.text_obj_enabled,
    );
    let mut maps = state.keymaps.borrow_mut();
    if maps.enabled == enabled {
        return Ok(());
    }

    let rt = state.runtime.get().expect("initialized plugin");
    let api = &rt.api;
    let funcs = &rt.funcs;
    for mode in ["n", "x", "o", "i"] {
        let globals: Vec<Table> = api.call_function("nvim_get_keymap", mode)?;
        let mut current = HashMap::new();
        for map in globals {
            if let Ok(lhs) = map.raw_get::<String>("lhs") {
                current.insert(lhs, map);
            }
        }
        for &(modes, suffix, default, action) in KEYS {
            let (previous, enable) = match action {
                Action::TextObject(_) => (maps.enabled.1, enabled.1),
                _ => (maps.enabled.0, enabled.0),
            };
            if previous == enable || !modes.contains(mode) {
                continue;
            }
            let plug = format!("<Plug>(matchup-{suffix})");
            let keys = [Some(plug.as_str()), default].into_iter().flatten();
            if !enable {
                for lhs in keys {
                    maps.remove(lua, api, mode, lhs, current.get(lhs))?;
                }
                continue;
            }
            let callback = action.callback(lua, state, mode)?;
            let opts = lua.create_table()?;
            opts.set("callback", callback.clone())?;
            opts.set("desc", action.description())?;
            opts.set("silent", true)?;
            opts.set("noremap", true)?;
            for lhs in keys {
                let existing = current.get(lhs);
                let matchit = existing
                    .and_then(|m| m.raw_get::<String>("rhs").ok())
                    .filter(|rhs| bundled(mode, lhs, rhs));
                if existing.is_some() && matchit.is_none() {
                    continue;
                }
                if Some(lhs) == default
                    && funcs.call_function::<i64>("hasmapto", (plug.as_str(), mode))? != 0
                {
                    continue;
                }
                api.call_function::<()>("nvim_set_keymap", (mode, lhs, "", &opts))?;
                maps.installed.insert(
                    (mode, lhs.to_owned()),
                    Installed {
                        callback: callback.clone(),
                        matchit,
                    },
                );
            }
        }
    }
    maps.enabled = enabled;
    Ok(())
}
