//! Standalone before/after benchmarks. Set MRS_ROOT to select a release build.
//! Include the editor calls and validate every result to catch false speedups.

use std::time::Instant;

use super::*;

fn measure(name: &str, n: usize, mut op: impl FnMut(usize) -> Result<bool>) -> Result<()> {
    let mut times = Vec::with_capacity(n);
    for i in 0..=n {
        let start = Instant::now();
        let valid = op(i)?;
        let elapsed = start.elapsed();
        if !valid {
            return Err(Error::runtime(format!("{name} failed on iteration {i}")));
        }
        if i != 0 {
            times.push(elapsed.as_secs_f64() * 1e6);
        }
    }
    times.sort_unstable_by(f64::total_cmp);
    eprintln!(
        "{name:>28} median {:9.3} us  p95 {:9.3} us",
        times[n.div_ceil(2) - 1],
        times[(95 * n).div_ceil(100) - 1]
    );
    Ok(())
}

fn rss(n: &Editor) -> Result<i64> {
    n.lua.gc_collect()?;
    n.vim
        .get::<Table>("uv")?
        .call_function("resident_set_memory", ())
}

pub(super) fn run(n: &Editor) -> Result<()> {
    n.setup(false, false)?;
    n.buffer(&["()".repeat(10000)], "")?;
    let get = |dir| -> Result<Table> {
        n.m.call_function("get_delim", (dir, "both_all", n.lua.create_table()?))
    };
    let pair_col =
        |line, col, index| -> Result<usize> { n.matches(line, col)?.get::<Table>(index)?.get(3) };
    for dir in ["current", "next", "prev"] {
        measure(&format!("classic {dir} first"), 50, |_| {
            Ok(get(dir)?.get::<usize>("cnum")? == 1)
        })?;
    }
    measure("classic last pair", 50, |_| {
        Ok(pair_col(1, 20000, 1)? == 19999)
    })?;
    n.b.set("match_words", r"\<if\>:\<end\>")?;
    n.at(1, 20000)?;
    measure("mixed last pair", 30, |_| {
        Ok(pair_col(1, 20000, 1)? == 19999)
    })?;
    measure("mixed prev", 30, |_| {
        Ok(get("prev")?.get::<usize>("cnum")? == 20000)
    })?;
    n.replace(
        0,
        1,
        &[format!(
            "{}  if {} end",
            "()".repeat(10000),
            "x ".repeat(12)
        )],
    )?;
    measure("mixed keyword", 30, |_| Ok(pair_col(1, 20031, 1)? == 20003))?;
    n.at(1, 20007)?;
    measure("mixed miss", 30, |_| {
        let d: Option<Table> =
            n.m.call_function("get_delim", ("current", "both_all", n.lua.create_table()?))?;
        Ok(d.is_none())
    })?;
    n.buffer(&[format!("({})", "()".repeat(2500))], "")?;
    measure(
        "classic nested open",
        50,
        |_| Ok(pair_col(1, 1, 2)? == 5002),
    )?;
    measure("classic nested close", 50, |_| {
        Ok(pair_col(1, 5002, 1)? == 1)
    })?;
    n.buffer(&["(x)"], "")?;
    measure("classic short", 1000, |_| Ok(pair_col(1, 1, 2)? == 3))?;
    n.buffer(&["local function foo()", " return 1", "end"], "lua")?;
    measure("classic Lua", 300, |_| {
        let pair = n.matches(1, 7)?;
        Ok(pair.get::<Table>(pair.raw_len())?.get::<usize>(2)? == 3)
    })?;
    let mut blocks = vec!["if ok then"];
    for _ in 0..330 {
        blocks.extend(["if ok then", "else", "end"]);
    }
    blocks.extend(["else", "  return x", "end"]);
    n.buffer(&blocks, "lua")?;
    measure("classic Lua blocks", 30, |i| {
        let row = if i % 2 == 0 { 1 } else { blocks.len() };
        let pair = n.matches(row, 1)?;
        Ok(pair.raw_len() == 3
            && pair.get::<Table>(1)?.get::<usize>(2)? == 1
            && pair.get::<Table>(2)?.get::<usize>(2)? == blocks.len() - 2
            && pair.get::<Table>(3)?.get::<usize>(2)? == blocks.len())
    })?;
    // A single unbounded rule such as a Lua long comment or a Vim heredoc
    // should not force a miss to revisit every preceding pair on the line.
    let long_line = format!("{}word", "foo(x) ".repeat(1500));
    for ft in ["lua", "vim", "html", "c"] {
        n.buffer(&[&long_line], ft)?;
        check!(pair_col(1, 4, 2)?, 6);
        measure(&format!("classic {ft} long miss"), 25, |i| {
            Ok(n.get("current", "both_all", 1, long_line.len() - i % 4, 0)?
                .is_none())
        })?;
    }
    // The name of a heredoc or HTML tag can start only after its marker.
    // Exercise a directional scan across rows that lack those markers.
    let plain = vec!["word123 other_word abcde xyz repeated text"; 250];
    for ft in ["vim", "html"] {
        n.buffer(&plain, ft)?;
        measure(&format!("classic {ft} prev miss"), 25, |_| {
            Ok(n.get("prev", "open", plain.len(), 1, 0)?.is_none())
        })?;
    }

    n.buffer(&vec!["(x)    -- a simple line with text in it"; 25000], "")?;
    measure("large buffer move", 240, |i| {
        n.at(10000 + i, 1)?;
        Ok(get("current")?.get::<usize>("lnum")? == 10000 + i)
    })?;
    let memory = rss(n)?;
    measure("large buffer edit", 240, |i| {
        let line = format!("({i})");
        n.replace(11000, 11001, &[line.as_str()])?;
        Ok(pair_col(11001, 1, 2)? == line.len())
    })?;
    eprintln!(
        "RSS change during edits (KiB) {}",
        (rss(n)? - memory) / 1024
    );

    n.setup(false, true)?;
    n.at(11001, 1)?;
    n.cmd("redraw")?;
    measure("classic highlight", 150, |_| {
        n.highlight(true)?;
        Ok(n.marks()?.len() == 2)
    })?;

    n.m.call_function::<()>(
        "setup",
        dict!(n,"treesitter"=>dict!(n,"enable"=>false),
            "matchparen"=>dict!(n,"enable"=>false),
            "delim"=>dict!(n,"stopline"=>25000)),
    )?;
    let mut lines = vec!["  (x)"; 25_000];
    lines[0] = "(";
    lines[24_999] = ")";
    n.buffer(&lines, "")?;
    measure("large complete match", 15, |_| {
        let pair = n.matches(1, 1)?;
        Ok(pair.raw_len() == 2 && pair.get::<Table>(2)?.get::<usize>(2)? == 25_000)
    })?;
    let mut lines = vec!["  (x)"; 504];
    lines[0] = "(";
    lines[502] = "  target";
    lines[503] = ")";
    n.buffer(&lines, "")?;
    n.at(503, 3)?;
    measure("classic enclosing", 25, |_| {
        Ok(n.surrounding(1, false)? == Some([1, 504]))
    })?;
    let incomplete = format!("{{{} x }}", "(".repeat(1000));
    for (ft, label) in [
        ("", "incomplete nesting"),
        ("lua", "incomplete Lua nesting"),
    ] {
        n.buffer(&[incomplete.as_str()], ft)?;
        n.at(1, 1003)?;
        measure(label, 10, |_| {
            let [open, close]: [Table; 2] = n.m.call_function("get_surrounding_at", (1, false))?;
            Ok(open.get::<usize>("cnum")? == 1 && close.get::<usize>("cnum")? == incomplete.len())
        })?;
    }

    n.setup(true, false)?;
    let dense = "f(1); ".repeat(2500);
    n.buffer(&[&dense], "lua")?;
    let last = dense.len() - 4;
    check!(n.current(1, last)?.get::<i64>("set")? < 0);
    measure("TS dense matching", 100, |i| {
        let col = last - (i % 80) * 6;
        Ok(pair_col(1, col, 2)? == col + 2)
    })?;

    // A grammar can own the outer function while classic rules handle all
    // its brackets. Look for the list around 500 completed call expressions.
    let mut python = vec!["        f(x),"; 505];
    python[0] = "def outer():";
    python[1] = "    value = [";
    python[502] = "        target";
    python[503] = "    ]";
    python[504] = "    return value";
    n.buffer(&python, "python")?;
    check!(n.current(1, 1)?.get::<i64>("set")? < 0);
    let enclosing = |i: usize| {
        n.at(503, 9 + i % 5)?;
        Ok(n.surrounding(1, false)? == Some([2, 504]))
    };
    measure("TS Python enclosing", 9, enclosing)?;
    n.cmd("syntax enable")?;
    measure("TS Python with syntax", 9, enclosing)?;
    // Move the close on every edit. Returning stale endpoints must fail
    // even when the cursor stays on the same line.
    measure("TS Python edit with syntax", 9, |i| {
        let close = if i % 2 == 0 {
            n.replace(503, 503, &[""])?;
            505
        } else {
            n.replace::<&str>(503, 504, &[])?;
            504
        };
        n.at(503, 9 + i % 5)?;
        Ok(n.surrounding(1, false)? == Some([2, close]))
    })?;
    n.b.set("match_skip", "r:^##")?;
    measure("TS Python prefix skip", 9, enclosing)?;
    // Dynamic expressions must still run on every access, including on
    // repeated lookups that can reuse the Tree-sitter query results.
    n.b.set("match_skip", "0")?;
    measure("TS Python expression", 9, enclosing)?;
    n.cmd("syntax off")?;

    let mut lines = Vec::with_capacity(1500);
    for i in 1..=300 {
        lines.push(format!("local function f{i}(x)"));
        lines.extend(["  if x then", "    return true", "  end", "end"].map(String::from));
    }
    n.buffer(&lines, "lua")?;
    let ts = |l| -> Result<bool> {
        let d = n.current(l, 7)?;
        Ok(d.get::<i64>("set")? < 0 && d.get::<usize>("lnum")? == l)
    };
    let ts_pair =
        || -> Result<bool> { Ok(n.matches(751, 7)?.get::<Table>(3)?.get::<usize>(2)? == 755) };
    measure("TS current", 100, |_| ts(751))?;
    measure("TS matching", 100, |_| ts_pair())?;
    measure("TS adjacent", 100, |i| ts(751 + 5 * (i % 60)))?;
    measure("TS alternating", 100, |i| {
        ts(if i % 2 == 1 { 751 } else { 1 })
    })?;
    for (dir, offset) in [("next", 3), ("prev", -1)] {
        // Traverse the same 400 lines three times. This includes both
        // first visits and returns to an earlier query block.
        measure(&format!("TS {dir} moving"), 240, |i| {
            let l = 503 + 5 * (i % 80);
            n.at(l, 7)?;
            let d = n.require(dir, "open", l, 7, 0)?;
            Ok(d.get::<i64>("set")? < 0 && d.get::<i64>("lnum")? == l as i64 + offset)
        })?;
    }
    measure("TS same text edit", 240, |_| {
        n.replace(752, 753, &["    return true"])?;
        ts_pair()
    })?;
    measure("TS single edit", 60, |i| {
        n.replace(752, 753, &[format!("    return {i}")])?;
        ts_pair()
    })?;

    n.setup(true, true)?;
    n.at(751, 7)?;
    n.cmd("redraw")?;
    measure("TS highlight", 80, |_| {
        n.highlight(true)?;
        Ok(n.marks()?.len() == 3)
    })?;

    // A wide outer scope needs a separate query from its cursor block.
    // Alternate with a small scope far enough away to use a third block.
    n.replace(1500, 1500, &["end"])?;
    n.replace(0, 0, &["do"])?;
    measure("TS mixed scopes", 80, |i| {
        let (line, col, last) = if i % 2 == 0 {
            (1, 1, 1502)
        } else {
            (752, 7, 756)
        };
        let pair = n.matches(line, col)?;
        let close = pair.get::<Table>(pair.raw_len())?;
        Ok(close.get::<usize>(2)? == last && close.get::<String>(1)? == "end")
    })?;

    n.setup(false, true)?;
    let mut lines = vec![String::new(); 100];
    lines[0] = "(".into();
    lines[99] = format!(") {}", "界".repeat(2000));
    n.buffer(&lines, "")?;
    n.wo.set("number", true)?;
    n.cmd("redraw")?;
    measure("offscreen highlight", 30, |_| {
        n.highlight(true)?;
        Ok(n.wo.get::<String>("statusline")?.contains("MatchParen"))
    })
}
