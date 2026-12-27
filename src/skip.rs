//! Evaluation of skip expressions (`b:match_skip`), port of
//! `s:init_delim_skip` (loader.vim:697) and `matchup#delim#skip`
//! (delim.vim:868-935).

use fancy_regex::Regex;
use nvim_oxi::{Array, Object};
use once_cell::sync::Lazy;

use crate::vimregex::{translate_buffer, BufferOpts, Opts};

fn skip_options(word: &str) -> BufferOpts {
    BufferOpts::from(&Opts {
        word: word.to_owned(),
        captures: false,
        ..Opts::default()
    })
}

static RE_COMMENT_STRING: Lazy<Regex> = Lazy::new(|| Regex::new("(?i)(?:String|Comment)").unwrap());

#[derive(Clone)]
pub enum SkipKind {
    /// No b:match_skip: skip when in a comment or string
    /// (matchup#util#in_comment_or_string).
    Default,
    /// `s:re` / `S:re`: syntax group name at position (un)matched.
    /// `empty` is the result for the empty syntax name, i.e. the answer
    /// whenever syntax highlighting is inactive (synID() == 0).
    Syn {
        re: Regex,
        invert: bool,
        empty: bool,
    },
    /// `r:re` / `R:re`: line prefix up to position (un)matched.
    Prefix { re: Regex, invert: bool },
    /// Arbitrary user expression prepared once per pattern configuration.
    Raw { expr: SkipExpr },
}

/// Compile b:match_skip into an evaluator.
/// Port of s:init_delim_skip (loader.vim:697-728).
pub fn compile_skip(match_skip: &str, word: &str) -> SkipKind {
    compile_buffer_skip(match_skip, &skip_options(word))
}

pub(crate) fn compile_buffer_skip(match_skip: &str, opts: &BufferOpts) -> SkipKind {
    if match_skip.is_empty() {
        return SkipKind::Default;
    }
    let cs: Vec<char> = match_skip.chars().collect();
    if cs.len() >= 2 && matches!(cs[0], 's' | 'S' | 'r' | 'R') && cs[1] == ':' {
        let rest: String = cs[2..].iter().collect();
        let invert = cs[0] == 'S' || cs[0] == 'R';
        let syntax = cs[0] == 's' || cs[0] == 'S';
        // `=~?` : case-insensitive, unanchored
        if let Ok(t) = translate_buffer(
            &rest,
            &BufferOpts {
                ignorecase: true,
                ..opts.clone()
            },
        ) {
            if t.prefix_checks.is_empty() {
                if let Ok(re) = Regex::new(&t.pattern) {
                    return if syntax {
                        let empty = re.is_match("").unwrap_or(false) != invert;
                        SkipKind::Syn { re, invert, empty }
                    } else {
                        SkipKind::Prefix { re, invert }
                    };
                }
            }
        }
        // Fall back to evaluating the loader-built vimscript expression.
        let quoted = rest.replace('\'', "''");
        let expr = if syntax {
            format!(
                "synIDattr(synID(line('.'),col('.'),1),'name') {}? '{}'",
                if invert { "!~" } else { "=~" },
                quoted
            )
        } else {
            format!(
                "strpart(getline('.'),0,col('.')) {}? '{}'",
                if invert { "!~" } else { "=~" },
                quoted
            )
        };
        return SkipKind::Raw {
            expr: SkipExpr::new(&expr),
        };
    }

    // Generic vimscript expression: rewrite cursor-relative functions to
    // their effective-position variants (loader.vim:719-725).
    SkipKind::Raw {
        expr: SkipExpr::new(match_skip),
    }
}

/// Prepare cursor-relative expressions once. Recorded offsets are byte
/// boundaries in the template, so rendering only inserts decimal coordinates.
/// Vim retains responsibility for evaluating the user's expression.
#[derive(Clone)]
pub struct SkipExpr {
    text: String,
    positions: Vec<(usize, Coordinate)>,
    active: std::cell::Cell<bool>,
}

#[derive(Clone, Copy)]
enum Coordinate {
    Line,
    Column,
}

impl SkipExpr {
    fn new(expr: &str) -> Self {
        // Consume quoted strings before looking for calls. In particular a
        // pattern containing "col(" or "line(" is data, not a function call.
        static CALLS: Lazy<regex::Regex> = Lazy::new(|| {
            regex::Regex::new(r#"(?s)'(?:''|[^'])*'|"(?:\\.|[^"\\])*"|\b(getline|line|col)\(\s*(?:('\.'|"\.")\s*\))?"#).unwrap()
        });
        let mut text = String::from("(");
        let mut positions = Vec::new();
        let mut start = 0;
        for caps in CALLS.captures_iter(expr) {
            let Some(name) = caps.get(1) else { continue };
            let call = caps.get(0).unwrap();
            if expr[..call.start()].ends_with(['#', ':', '.']) {
                continue;
            }
            text.push_str(&expr[start..call.start()]);
            start = call.end();
            if caps.get(2).is_some() {
                match name.as_str() {
                    "getline" => {
                        text.push_str("getline(");
                        positions.push((text.len(), Coordinate::Line));
                        text.push(')');
                    }
                    "line" => positions.push((text.len(), Coordinate::Line)),
                    _ => positions.push((text.len(), Coordinate::Column)),
                }
            } else if expr[start..].starts_with(['\'', '"']) {
                // Literal marks and buffer boundaries already work in Vim.
                text.push_str(call.as_str());
            } else {
                // An argument such as b:pos may itself evaluate to '.'.
                // Resolve it exactly once and dispatch the call in Rust.
                text.push_str("v:lua.require'matchup_rs'.effective('");
                text.push_str(name.as_str());
                text.push_str("',");
            }
        }
        text.push_str(&expr[start..]);
        text.push_str(") ? 1 : 0");
        Self {
            text,
            positions,
            active: std::cell::Cell::new(false),
        }
    }

    fn render(&self, lnum: usize, cnum: usize) -> std::borrow::Cow<'_, str> {
        use std::fmt::Write;
        if self.positions.is_empty() {
            return self.text.as_str().into();
        }
        let mut out = String::with_capacity(self.text.len() + self.positions.len() * 8);
        let mut start = 0;
        for &(offset, coord) in &self.positions {
            out.push_str(&self.text[start..offset]);
            let n = match coord {
                Coordinate::Line => lnum,
                Coordinate::Column => cnum,
            };
            let _ = write!(out, "{n}");
            start = offset;
        }
        out.push_str(&self.text[start..]);
        out.into()
    }

    fn eval(&self, state: &crate::state::State, lnum: usize, cnum: usize) -> bool {
        // A user predicate can re-enter a lookup in this very buffer.
        if self.active.replace(true) {
            return false;
        }
        let previous = state.eff_pos();
        state.set_eff_pos(lnum as i64, cnum as i64);
        let result = crate::nvimrs::eval_as::<i64>(&self.render(lnum, cnum)).unwrap_or(0);
        state.set_eff_pos(previous.0, previous.1);
        self.active.set(false);
        result != 0
    }
}

/// Resolve nonliteral arguments to line(), col() and getline(). Preserve
/// marks, ranges and numeric arguments using the original builtins.
pub(crate) fn effective(
    state: &crate::state::State,
    name: &str,
    mut arg: mlua::Value,
    end: Option<mlua::Value>,
) -> mlua::Result<mlua::Value> {
    use mlua::{ObjectLike, Value};
    if !matches!(name, "line" | "col" | "getline") {
        return Ok(Value::Nil);
    }
    if matches!(&arg, Value::String(s) if s.as_bytes().as_ref() == b".") {
        let (line, col) = state.eff_pos();
        match name {
            "line" => return Ok(Value::Integer(line)),
            "col" => return Ok(Value::Integer(col)),
            _ => arg = Value::Integer(line),
        }
    }
    let Some(rt) = state.runtime.get() else {
        return Ok(Value::Nil);
    };
    match end {
        Some(end) => rt.funcs.call_function(name, (arg, end)),
        None => rt.funcs.call_function(name, arg),
    }
}

/// Syntax group name at position. `translate_id` corresponds to vim's
/// synID(lnum, cnum, 1) vs synID(lnum, cnum, 0).
pub fn syn_name(lnum: usize, cnum: usize, translate_id: bool) -> String {
    let id: i64 = crate::nvimrs::call_fn_as(
        "synID",
        &Array::from_iter([
            Object::from(lnum as i64),
            Object::from(cnum as i64),
            Object::from(if translate_id { 1i64 } else { 0i64 }),
        ]),
    )
    .unwrap_or(0);
    if id == 0 {
        return String::new();
    }
    crate::nvimrs::call_string(
        "synIDattr",
        &Array::from_iter([Object::from(id), crate::nvimrs::literal(c"name")]),
    )
    .unwrap_or_default()
}

/// Evaluate the skip expression at (lnum, cnum); `line` is the text of
/// lnum. Returns the raw expression value; the caller applies
/// invert_skip (XOR), mirroring matchup#delim#skip (delim.vim:868).
pub fn skip_at(
    state: &crate::state::State,
    kind: &SkipKind,
    line: &str,
    lnum: usize,
    cnum: usize,
    syntax_on: bool,
) -> bool {
    match kind {
        SkipKind::Default => {
            if !syntax_on {
                return false;
            }
            let name = syn_name(lnum, cnum, true);
            RE_COMMENT_STRING.is_match(&name).unwrap_or(false)
        }
        SkipKind::Syn { re, invert, empty } => {
            if !syntax_on {
                return *empty;
            }
            let name = syn_name(lnum, cnum, true);
            re.is_match(&name).unwrap_or(false) != *invert
        }
        SkipKind::Prefix { re, invert } => {
            let mut end = cnum.min(line.len());
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            re.is_match(&line[..end]).unwrap_or(false) != *invert
        }
        SkipKind::Raw { expr } => expr.eval(state, lnum, cnum),
    }
}

/// Advanced mid disambiguation (b:match_midmap), port of
/// matchup#delim#skip1/skip2 (delim.vim:900-914).
#[derive(Clone)]
pub enum MidSkip {
    /// skip1: [syntax pattern, word pattern]
    Skip1 { syn_re: Regex, word_re: Regex },
    /// skip2: strike pattern
    Skip2 { strike_re: Regex },
}

impl MidSkip {
    pub fn compile_skip1(syn: &str, word: &str, word_class: &str) -> Option<MidSkip> {
        Self::compile_buffer_skip1(syn, word, &skip_options(word_class))
    }

    pub(crate) fn compile_buffer_skip1(
        syn: &str,
        word: &str,
        opts: &BufferOpts,
    ) -> Option<MidSkip> {
        // `=~#`: case-sensitive; word pattern is anchored at the start of
        // the text from the cursor position.
        let opts = BufferOpts {
            ignorecase: false,
            ..opts.clone()
        };
        let syn_t = translate_buffer(syn, &opts).ok()?;
        let word_t = translate_buffer(word, &opts).ok()?;
        if !syn_t.prefix_checks.is_empty() || !word_t.prefix_checks.is_empty() {
            return None;
        }
        Some(MidSkip::Skip1 {
            syn_re: Regex::new(&syn_t.pattern).ok()?,
            word_re: Regex::new(&format!("^(?:{})", word_t.pattern)).ok()?,
        })
    }

    pub fn compile_skip2(strike: &str, word_class: &str) -> Option<MidSkip> {
        Self::compile_buffer_skip2(strike, &skip_options(word_class))
    }

    pub(crate) fn compile_buffer_skip2(strike: &str, opts: &BufferOpts) -> Option<MidSkip> {
        let t = translate_buffer(
            strike,
            &BufferOpts {
                ignorecase: false,
                ..opts.clone()
            },
        )
        .ok()?;
        if !t.prefix_checks.is_empty() {
            return None;
        }
        Some(MidSkip::Skip2 {
            strike_re: Regex::new(&format!("^(?:{})", t.pattern)).ok()?,
        })
    }

    /// Evaluate; `base` is the underlying skip closure.
    pub fn eval<F: Fn() -> bool>(&self, line: &str, lnum: usize, cnum: usize, base: F) -> bool {
        let mut start = (cnum - 1).min(line.len());
        while start > 0 && !line.is_char_boundary(start) {
            start -= 1;
        }
        let suffix = &line[start..];
        match self {
            MidSkip::Skip1 { syn_re, word_re } => {
                if word_re.is_match(suffix).unwrap_or(false) {
                    return base();
                }
                let s = syn_name(lnum, cnum, false);
                !syn_re.is_match(&s).unwrap_or(false) || base()
            }
            MidSkip::Skip2 { strike_re } => strike_re.is_match(suffix).unwrap_or(false) || base(),
        }
    }
}

/// Syntax stack constraint from a `\g{syn;pattern;offset}` annotation.
pub(crate) struct SyntaxConstraint {
    re: Option<Regex>,
    invert: bool,
    offset: isize,
}

impl SyntaxConstraint {
    pub(crate) fn new(arg: &str, opts: &BufferOpts) -> Self {
        let (pat, offset) = arg.split_once(';').unwrap_or((arg, "0"));
        let invert = pat.starts_with('!');
        let pat = pat.strip_prefix('!').unwrap_or(pat);
        let opts = BufferOpts {
            ignorecase: false,
            ..opts.clone()
        };
        // Translate Vim syntax before wrapping in a Rust non-capturing group.
        let re = translate_buffer(pat, &opts)
            .ok()
            .filter(|t| t.prefix_checks.is_empty())
            .and_then(|t| Regex::new(&format!("^(?:{})$", t.pattern)).ok());
        Self {
            re,
            invert,
            offset: offset.parse().unwrap_or(0),
        }
    }

    pub(crate) fn accepts(&self, lnum: usize, cnum: usize) -> bool {
        let Some(re) = &self.re else {
            return self.invert;
        };
        let col = cnum.saturating_add_signed(self.offset);
        let stack: Array = crate::nvimrs::call_fn_as(
            "synstack",
            &Array::from_iter([Object::from(lnum as i64), Object::from(col as i64)]),
        )
        .unwrap_or_default();
        let found = stack
            .into_iter()
            .filter_map(|id| i64::try_from(id).ok())
            .any(|id| {
                let args = Array::from_iter([Object::from(id), crate::nvimrs::literal(c"name")]);
                crate::nvimrs::call_string("synIDattr", &args)
                    .is_some_and(|name| re.is_match(&name).unwrap_or(false))
            });
        found != self.invert
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_skip_matches_line_prefix() {
        let kind = match compile_skip(r"r:\\\@<!\%(\\\\\)*%", "\\w") {
            SkipKind::Prefix { re, invert } => {
                assert!(!invert);
                re
            }
            _ => panic!("expected Prefix"),
        };
        // unescaped % (even number of preceding backslashes) matches
        assert!(kind.is_match(r"\\%").unwrap());
        assert!(kind.is_match("%").unwrap());
        // escaped % (odd number) does not
        assert!(!kind.is_match(r"\%").unwrap());
    }

    #[test]
    fn skip_expression_resolves_candidate_positions() {
        let expr = SkipExpr::new(r#"getline('.') =~ '^#' && col( "." ) > 2 && line('.') == 12"#);
        assert_eq!(
            expr.render(12, 41),
            "(getline(12) =~ '^#' && 41 > 2 && 12 == 12) ? 1 : 0"
        );
        assert_eq!(
            expr.render(2, 1),
            "(getline(2) =~ '^#' && 1 > 2 && 2 == 12) ? 1 : 0"
        );
    }

    #[test]
    fn skip_expression_preserves_quotes_namespaces_and_marks() {
        let expr = r#"Myline(x) + line('$') + api#col('.') + "col('.')" + 'line(''.'')'"#;
        assert_eq!(
            SkipExpr::new(expr).render(12, 41),
            format!("({expr}) ? 1 : 0")
        );
    }
}
