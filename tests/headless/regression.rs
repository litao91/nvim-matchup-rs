use super::*;

type Case = (&'static str, fn(&Editor) -> Result<()>);

pub(super) fn run(n: &Editor) -> Result<()> {
    let mut passed = 0;
    let mut total = 0;
    for &(name, test) in SETUP
        .iter()
        .chain(CLASSIC)
        .chain(MOTIONS)
        .chain(TREESITTER)
        .chain(HIGHLIGHT)
    {
        total += 1;
        match test(n) {
            Ok(()) => {
                eprintln!("ok   {name}");
                passed += 1;
            }
            Err(err) => eprintln!("FAIL {name}\n{err}"),
        }
    }
    eprintln!("REGRESSION {passed} of {total} passed");
    check!(passed, total);
    Ok(())
}

const SETUP: &[Case] = &[(
    "setup preserves custom maps, aliases and matchit defaults",
    |n| {
        let set = |mode: &str, key: &str, rhs: &str| {
            n.api
                .call_function::<()>("nvim_set_keymap", (mode, key, rhs, n.lua.create_table()?))
        };
        let del = |mode: &str, key: &str| n.api.call_function::<()>("nvim_del_keymap", (mode, key));
        let map = |mode: &str, key: &str| n.func::<Table>("maparg", (key, mode, false, true));
        let rhs = |key: &str| map("n", key)?.get::<String>("rhs");
        let setup = |maps: bool, motions: bool, objects: bool| {
            n.m.call_function::<()>(
                "setup",
                dict!(n,"mappings"=>maps,
                "motion"=>dict!(n,"enable"=>motions),"text_obj"=>dict!(n,"enable"=>objects),
                "matchparen"=>dict!(n,"enable"=>false),"treesitter"=>dict!(n,"enable"=>false)),
            )
        };
        let keymaps: Table = n.vim.get("keymap")?;
        let custom = n.lua.create_function(|_, ()| Ok(()))?;
        keymaps.call_function::<()>("set", ("n", "%", custom.clone()))?;
        set("n", "g%", "user_rhs")?;
        set("n", "[%", "<Plug>(MatchitNormalMultiBackward)")?;
        set("n", "<F4>", "<Plug>(matchup-]%)")?;
        setup(false, true, true)?;
        check!(map("n", "%")?.get::<mlua::Function>("callback")? == custom);
        check!(rhs("g%")?, "user_rhs");
        check!(rhs("[%")?, "<Plug>(MatchitNormalMultiBackward)");
        check!(map("o", "%")?.is_empty());
        setup(true, true, true)?;
        check!(map("n", "%")?.get::<mlua::Function>("callback")? == custom);
        check!(rhs("g%")?, "user_rhs");
        check!(map("n", "[%")?.contains_key("callback")?);
        check!(map("n", "]%")?.is_empty());
        check!(map("n", "<Plug>(matchup-]%)")?.contains_key("callback")?);
        check!(map("x", "a%")?.contains_key("callback")?);
        let callback: mlua::Function = map("o", "%")?.get("callback")?;
        setup(true, true, true)?;
        check!(map("o", "%")?.get::<mlua::Function>("callback")? == callback);
        keymaps.call_function::<()>(
            "set",
            (
                "o",
                "%",
                custom.clone(),
                dict!(n,"desc"=>"matchup: to matching delimiter"),
            ),
        )?;
        set("x", "a%", "custom_object")?;
        n.api.call_function::<()>(
            "nvim_buf_set_keymap",
            (0, "n", "z%", "local", n.lua.create_table()?),
        )?;
        setup(true, false, true)?;
        check!(map("o", "%")?.get::<mlua::Function>("callback")? == custom);
        check!(map("n", "<Plug>(matchup-]%)")?.is_empty());
        check!(rhs("[%")?, "<Plug>(MatchitNormalMultiBackward)");
        check!(rhs("z%")?, "local");
        n.api
            .call_function::<()>("nvim_buf_del_keymap", (0, "n", "z%"))?;
        check!(map("n", "z%")?.is_empty());
        check!(map("o", "i%")?.contains_key("callback")?);
        setup(true, true, false)?;
        check!(map("n", "z%")?.contains_key("callback")?);
        check!(map("o", "i%")?.is_empty());
        check!(map("x", "a%")?.get::<String>("rhs")?, "custom_object");
        setup(false, false, false)?;
        for (mode, key) in [
            ("n", "%"),
            ("n", "g%"),
            ("n", "[%"),
            ("n", "<F4>"),
            ("o", "%"),
            ("x", "a%"),
        ] {
            del(mode, key)?;
        }
        n.setup(false, false)?;
        check!(map("n", "%")?.contains_key("callback")?);
        Ok(())
    },
)];

const CLASSIC: &[Case] = &[
    (
        "buffer variables retain their values across native reads",
        |n| {
            n.setup(false, false)?;
            n.buffer(&["(x) IF END"], "")?;
            n.b.set("match_words", ["not", "a string"])?;
            n.b.set("match_skip", dict!(n, "nested" => ["a", "b"]))?;
            n.b.set("match_ignorecase", ["invalid"])?;
            for _ in 0..3 {
                n.matching(1, 1, &[("(", 1, 1), (")", 1, 3)])?;
                n.lua.gc_collect()?;
            }
            check!(n.b.get::<Vec<String>>("match_words")?, ["not", "a string"]);
            check!(
                n.b.get::<Table>("match_skip")?
                    .get::<Vec<String>>("nested")?,
                ["a", "b"]
            );
            check!(n.b.get::<Vec<String>>("match_ignorecase")?, ["invalid"]);
            n.b.set("match_words", "if:end")?;
            n.b.set("match_skip", "")?;
            for (flag, ic) in [(true, "1"), (false, "0")] {
                n.b.set("match_ignorecase", flag)?;
                let cfg: Table = n.m.call_function("buffer_config", ())?;
                check!(cfg.get::<String>("ignorecase")?, ic);
                check!(n.get("current", "open", 1, 5, 0)?.is_some(), flag);
            }
            Ok(())
        },
    ),
    (
        "explicit positions and cross-block searches in large buffers",
        |n| {
            n.setup(false, false)?;
            let mut lines = vec!["x"; 25000];
            lines[21503] = "(";
            lines[21632] = ")";
            n.buffer(&lines, "")?;
            n.at(1, 1)?;
            let pair = &[("(", 21504, 1), (")", 21633, 1)];
            n.matching(21504, 1, pair)?;
            n.matching(21633, 1, pair)?;
            check!(n.get("next", "close", 21504, 1, 128)?.is_none());
            check!(
                n.require("next", "close", 21504, 1, 129)?
                    .get::<usize>("lnum")?,
                21633
            );
            n.replace(21632, 21633, &["  )"])?;
            n.matching(21504, 1, &[("(", 21504, 1), (")", 21633, 3)])?;
            check!(n.cursor()?, [1, 0]);
            Ok(())
        },
    ),
    ("columns after invalid UTF-8 and on long lines", |n| {
        n.buffer(&["", &format!("{}(a)z", "x".repeat(100000))], "")?;
        let invalid = n.lua.create_string(b"x\xff\xe2\x94(a)")?;
        n.api
            .call_function::<()>("nvim_buf_set_lines", (0, 0, 1, false, [invalid]))?;
        n.matching(1, 5, &[("(", 1, 5), (")", 1, 7)])?;
        n.at(2, 100004)?;
        check!(n.surrounding(1, false)?, None);
        Ok(())
    }),
    ("multibyte pairs and overlapping keywords", |n| {
        n.buffer(&["「α「β」γ」", "ababa"], "")?;
        n.bo.set("matchpairs", "「:」")?;
        n.b.set("match_words", "aba:end")?;
        n.matching(1, 1, &[("「", 1, 1), ("」", 1, 16)])?;
        for (dir, col, expected) in [("current", 3, 3), ("next", 2, 3), ("prev", 2, 1)] {
            check!(
                n.require(dir, "open", 2, col, 0)?.get::<usize>("cnum")?,
                expected
            );
        }
        Ok(())
    }),
    (
        "Vim character classes respect iskeyword, case and Unicode",
        |n| {
            n.setup(false, false)?;
            let chars = [
                "a",
                "A",
                "x",
                "2",
                "_",
                ",",
                "-",
                " ",
                "\t",
                "ß",
                "δ",
                "界",
                "１",
                "K",
                "—",
                "😊",
                "\u{1F3FB}",
                "\u{1FA8A}",
                "\u{2070}",
                "\u{2081}",
                "\u{2095}",
            ];
            let lines = chars.map(|c| format!("{c}if"));
            n.buffer(&lines, "")?;
            n.bo.set("matchpairs", "")?;
            for isk in ["@,48-57,_,192-255", "a-z,^x,x,,,48-57", "@,32,9", ""] {
                n.bo.set("iskeyword", isk)?;
                for pat in [
                    r"\w",
                    r"\W",
                    r"\k",
                    r"\K",
                    r"\d",
                    r"\D",
                    r"\s",
                    r"\S",
                    r"\c\k",
                    r"\c\u",
                    r"\c\l",
                    r"\c\w",
                    r"\<if\>",
                    r"\c\<if\>",
                ] {
                    n.b.set("match_words", format!("{pat}:END"))?;
                    for (i, line) in lines.iter().enumerate() {
                        let pos = if pat.contains("if") {
                            chars[i].len()
                        } else {
                            0
                        };
                        let expected = n.func::<i64>("match", (line.as_str(), pat))? == pos as i64;
                        let found = n.get("current", "open", i + 1, pos + 1, 0)?.is_some();
                        if found != expected {
                            return Err(Error::runtime(format!(
                                "{pat:?} on {line:?} with isk={isk:?} returned {found}, expected {expected}"
                            )));
                        }
                    }
                }
            }
            Ok(())
        },
    ),
    (
        "filename, identifier and printable classes track changes to editor options",
        |n| {
            n.setup(false, false)?;
            let chars = [
                "A", "z", "5", "_", "-", ",", " ", "\t", "#", "é", "\u{a0}", "界", "😊",
                "\u{200b}", "\u{feff}",
            ];
            n.buffer(&chars, "")?;
            n.bo.set("matchpairs", "")?;
            let o = n.vim.get::<Table>("o")?;
            for (name, patterns) in [
                ("isfname", [r"\f", r"\F", r"\c\_f"]),
                ("isident", [r"\i", r"\I", r"\c\_i"]),
                ("isprint", [r"\p", r"\P", r"\c\_p"]),
            ] {
                let saved = o.get::<String>(name)?;
                let fixed = name == "isprint" && n.func::<i64>("has", "nvim-0.13")? != 0;
                let run = || -> Result<()> {
                    for pat in patterns {
                        n.b.set("match_words", format!("{pat}:END"))?;
                        for setting in [saved.as_str(), "a-z, 48-57, _,9,^160-255", ""] {
                            if fixed {
                                if setting != saved {
                                    continue;
                                }
                            } else {
                                o.set(name, setting)?;
                            }
                            for (i, text) in chars.iter().enumerate() {
                                let expected = n.func::<i64>("match", (*text, pat))? == 0;
                                let found = n.get("current", "open", i + 1, 1, 0)?.is_some();
                                if found != expected {
                                    return Err(Error::runtime(format!(
                                        "{pat:?} on {text:?} with {name}={setting:?} returned {found}, expected {expected}"
                                    )));
                                }
                            }
                        }
                    }
                    Ok(())
                };
                let result = run();
                if !fixed {
                    o.set(name, saved)?;
                }
                result?;
            }
            n.b.set("match_words", r"\k:END")?;
            n.bo.set("iskeyword", "@")?;
            for lisp in [false, true, false] {
                n.bo.set("lisp", lisp)?;
                check!(n.get("current", "open", 5, 1, 0)?.is_some(), lisp);
            }
            Ok(())
        },
    ),
    (
        "a shorter rule cannot hide a covering delimiter at the same start",
        |n| {
            n.buffer(&["abcd stop", "<alpha> </alpha>", "界x終"], "")?;
            n.b.set(
                "match_words",
                r"a:stop,abcd:stop,<:>,<\(\a\+\)>:</\1>,界:止,界x:終",
            )?;
            // At the first byte the first rule still has priority.
            check!(n.current(1, 1)?.get::<String>("match")?, "a");
            for c in 2..=4 {
                n.matching(1, c, &[("abcd", 1, 1), ("stop", 1, 6)])?;
            }
            n.matching(2, 3, &[("<alpha>", 2, 1), ("</alpha>", 2, 9)])?;
            n.matching(3, 4, &[("界x", 3, 1), ("終", 3, 5)])
        },
    ),
    ("highlight prefixes retain the full cursor hit area", |n| {
        n.buffer(&["opening middle closed"], "")?;
        n.b.set(
            "match_words",
            r"open\g{hlend}ing:mid\g{hlend}dle:close\g{hlend}d",
        )?;
        for col in [7, 14, 21] {
            n.matching(
                1,
                col,
                &[("opening", 1, 1), ("middle", 1, 9), ("closed", 1, 16)],
            )?;
            let result: Table = n.m.call_function("get_matching_at", (1, col, true))?;
            let delims: [Table; 3] = result.get("delims")?;
            for (d, prefix) in delims.iter().zip(["open", "mid", "close"]) {
                check!(d.get::<String>(1)?, prefix);
            }
        }
        let gap: Option<Table> = n.m.call_function("get_matching_at", (1, 8, true))?;
        check!(gap.is_none());
        Ok(())
    }),
    ("failed adjacent openers do not hide outer pairs", |n| {
        for text in ["{(x}", "{((x}", "{(界}", "{()x}", "{(x(y)}"] {
            n.buffer(&[text], "")?;
            n.at(1, text.find(['x', '界']).unwrap() + 1)?;
            for skip in ["", "0"] {
                n.b.set("match_skip", skip)?;
                let [a, b]: [Table; 2] = n.m.call_function("get_surrounding_at", (1, false))?;
                check!(a.get::<usize>("cnum")?, 1);
                check!(b.get::<usize>("cnum")?, text.len());
                check!(n.surrounding(2, false)?, None);
            }
        }
        Ok(())
    }),
    (
        "counted patterns keep their commas and neighboring delimiter sets",
        |n| {
            n.buffer(&["abcab end", "X Y"], "")?;
            for pat in [r"a.\{-1,4}b", r"a.\{-1\,4}b", r"a.\{-1,4\}b"] {
                n.b.set("match_words", format!(r"{pat}:end,X:Y"))?;
                n.matching(1, 1, &[("abcab", 1, 1), ("end", 1, 7)])?;
                n.matching(2, 1, &[("X", 2, 1), ("Y", 2, 3)])?;
            }
            Ok(())
        },
    ),
    (
        "variable prefixes respect greediness across the visible start",
        |n| {
            n.buffer(&["abc!abc!abc end", "   x (aa) !!!"], "")?;
            n.b.set("match_words", r"\S\+\zsabc:end")?;
            check!(n.get("current", "open", 1, 5, 0)?.is_none());
            check!(n.require("next", "open", 1, 1, 0)?.get::<usize>("cnum")?, 9);
            for col in [9, 13] {
                n.matching(1, col, &[("abc", 1, 9), ("end", 1, 13)])?;
            }
            n.b.set("match_words", r"^\s*\zs.\{-}\ze!:end")?;
            check!(n.get("current", "open", 2, 3, 0)?.is_none());
            let d = n.require("current", "open", 2, 4, 0)?;
            check!(d.get::<String>("match")?, "x (aa) ");
            check!(d.get::<usize>("cnum")?, 4);
            Ok(())
        },
    ),
    ("distant starts keep their anchors and lookarounds", |n| {
        let token = "界x".repeat(30);
        n.buffer(&[""], "")?;
        for (prefix, pat, valid) in [
            ("", r"^界.\+", true),
            ("   ", r"\%(^\s*\)\@<=界.\+", true),
            (" x ", r"\%(^\s*\)\@<=界.\+", false),
            ("<", r"<\@<=界.\+", true),
            ("#", r"<\@<=界.\+", false),
            ("=<<  ", r"\%(=<<\s\+\)\@<=界.\+", true),
            ("=   ", r"\%(=<<\s\+\)\@<=界.\+", false),
            ("=<<   ", r"=<<\s\+\zs界.\+\ze!", true),
        ] {
            n.b.set("match_words", format!("界:short,{pat}:finish"))?;
            let line = format!("{prefix}{token}!");
            n.replace(0, 1, &[line.as_str()])?;
            let d = n.get("current", "open", 1, line.len() - 1, 0)?;
            check!(d.is_some(), valid);
            if let Some(d) = d {
                check!(d.get::<usize>("cnum")?, prefix.len() + 1);
                for dir in ["next", "prev"] {
                    let col = if dir == "next" { 1 } else { line.len() };
                    let d = n.require(dir, "open", 1, col, 0)?;
                    check!(
                        d.get::<usize>("cnum")?,
                        if dir == "next" {
                            prefix.len() + 1
                        } else {
                            prefix.len() + token.len() - 3
                        }
                    );
                }
            }
        }
        Ok(())
    }),
    ("directional searches retain tag and heredoc markers", |n| {
        n.buffer(
            &["plain", "plain", "界 =<<   TAG", "done", "<item>", "finish"],
            "",
        )?;
        n.bo.set("matchpairs", "")?;
        let words = r"\%(=<<\s\+\)\@<=\S\+:done,<\@<=\a\+:finish";
        for config in [words.to_string(), format!("{words},other:end")] {
            n.b.set("match_words", config)?;
            check!(n.get("prev", "open", 2, 5, 0)?.is_none());
            check!(n.get("next", "open", 6, 1, 0)?.is_none());
            for (dir, from, expected) in [
                ("next", 1, "TAG"),
                ("prev", 4, "TAG"),
                ("next", 4, "item"),
                ("prev", 6, "item"),
            ] {
                check!(
                    n.require(dir, "open", from, 1, 0)?.get::<String>("match")?,
                    expected
                );
            }
            n.matching(3, 11, &[("TAG", 3, 11), ("done", 4, 1)])?;
        }
        n.replace(1, 2, &["other"])?;
        check!(
            n.require("next", "open", 1, 1, 0)?.get::<String>("match")?,
            "other"
        );
        Ok(())
    }),
    ("reverse lookups across dense and multibyte text", |n| {
        let prefix = "界()".repeat(400);
        let nested = "if end ".repeat(512);
        let line = format!("{prefix} if {nested}end");
        let open = prefix.len() + 2;
        let close = line.len() - 2;
        n.buffer(&[line], "")?;
        n.b.set("match_words", r"\<if\>:\<end\>")?;
        n.matching(1, close + 2, &[("if", 1, open), ("end", 1, close)])?;
        // The assertion to the left of a start, and the end of the word
        // to its right, may both fall outside the current batch.
        for chars in [4, 5, 6, 26, 27, 111, 112, 113] {
            let word = format!("a{}b", "界".repeat(chars));
            let line = format!("{prefix} //{word}! end");
            let col = prefix.len() + 4;
            let last = col + word.len() - 1;
            n.replace(0, 1, &[line.as_str()])?;
            for pattern in [r"/\+\zsa界\+b\ze!", &format!(r"//\zsa界\{{{chars}}}b\ze!")] {
                n.b.set("match_words", format!("{pattern}:end"))?;
                for dir in ["current", "prev"] {
                    let d = n.require(dir, "open", 1, last, 0)?;
                    check!(d.get::<usize>("cnum")?, col);
                    check!(d.get::<String>("match")?, word);
                }
                check!(n.get("current", "open", 1, last + 1, 0)?.is_none(), true);
            }
        }
        Ok(())
    }),
    ("class, wildcard, quantified and Unicode prefixes", |n| {
        for (pat, word) in [
            (r"\w\+", "abc"),
            (r"\a\+", "ABC"),
            (".x", "zx"),
            (r"a\+b", "aaab"),
            (r"a*\zsb", "b"),
            (r"\cé", "É"),
        ] {
            n.buffer(&[word], "")?;
            n.b.set("match_words", format!("{pat}:end"))?;
            check!(n.current(1, 1)?.get::<String>("match")?, word);
        }
        Ok(())
    }),
    (
        "local backreferences and atomic groups survive candidate scans",
        |n| {
            n.setup(false, false)?;
            n.buffer(&["fooaa", "fooa", "X"], "")?;
            n.bo.set("matchpairs", "")?;
            n.b.set("match_words", r"\%(foo\)\(a\)\1:X")?;
            let pair = &[("fooaa", 1, 1), ("X", 3, 1)];
            n.matching(1, 1, pair)?;
            n.matching(3, 1, pair)?;
            check!(
                n.require("next", "open", 1, 1, 0)?.get::<String>("match")?,
                "fooaa"
            );
            check!(n.require("prev", "open", 3, 1, 0)?.get::<usize>("lnum")?, 1);
            // A union must keep each alternative's local group numbering.
            n.b.set("match_words", r"\(b\)\1:Y,\%(foo\)\(a\)\1:X")?;
            check!(
                n.require("next", "open", 1, 1, 0)?.get::<String>("match")?,
                "fooaa"
            );
            check!(n.require("prev", "open", 3, 1, 0)?.get::<usize>("lnum")?, 1);
            n.replace(0, 2, &["aab", "ab"])?;
            n.b.set("match_words", r"\%(a\+\)\@>ab:X")?;
            check!(n.get("next", "open", 1, 1, 0)?.is_none());
            check!(n.get("current", "open", 1, 1, 0)?.is_none());
            Ok(())
        },
    ),
    ("identical sides still require whole words", |n| {
        n.buffer(&["xx axx xx"], "")?;
        n.b.set("match_words", r"\<xx\>:\<xx\>")?;
        n.matching(1, 8, &[("xx", 1, 1), ("xx", 1, 8)])
    }),
    (
        "single-pass block matches agree with expression skips and preserve their order",
        |n| {
            n.buffer(&["A A M Z M Z"], "")?;
            let pair = &[("A", 1, 1), ("M", 1, 9), ("Z", 1, 11)];
            for (col, calls) in [
                (1, "1 3 7 11 3 5 7 9 "),
                (9, "9 7 3 1 7 5 3 11 "),
                (11, "11 7 3 1 9 7 5 3 "),
            ] {
                n.b.set("match_words", "A:M:Z")?;
                n.b.set("match_skip", "")?;
                n.matching(1, col, pair)?;
                n.b.set("order", "")?;
                n.b.set(
                    "match_skip",
                    "setbufvar(bufnr(), 'order', b:order . col('.') . ' ')",
                )?;
                n.matching(1, col, pair)?;
                check!(n.b.get::<String>("order")?, calls);
            }
            // With overlapping alternatives a close nests the pair search
            // and simultaneously acts as a middle in the second pass.
            for words in ["A:[MZ]:Z", "A:M:[MZ]", "[AM]:M:Z"] {
                n.b.set("match_words", words)?;
                for col in [1, 3, 5, 7, 9, 11] {
                    n.b.set("match_skip", "")?;
                    let actual = n.matches(1, col)?;
                    n.b.set("match_skip", "0")?;
                    check!(n
                        .vim
                        .call_function::<bool>("deep_equal", (actual, n.matches(1, col)?))?);
                }
            }
            Ok(())
        },
    ),
    ("literal and dynamic positions in skip predicates", |n| {
        n.buffer(&["(a) (b)"], "")?;
        n.b.set("pos", ".")?;
        for expr in [
            "col('.') == 3 || col('.') == 5",
            "col(b:pos) == 3 || col(b:pos) == 5",
            "line(b:pos) == 1 && getline(b:pos) == '(a) (b)' && col('.') > 2 && col('.') < 6",
        ] {
            n.b.set("match_skip", expr)?;
            let pair = &[("(", 1, 1), (")", 1, 7)];
            n.matching(1, 1, pair)?;
            n.matching(1, 7, pair)?;
        }
        Ok(())
    }),
    ("enclosing matches follow changes to synmaxcol", |n| {
        n.buffer(&["   #(x", "#)", "text", ")"], "")?;
        n.b.set("match_skip", "r:#")?;
        n.at(1, 6)?;
        for (limit, end) in [(0, 2), (2, 4), (5, 2)] {
            n.bo.set("synmaxcol", limit)?;
            check!(n.surrounding(1, false)?, Some([1, end]));
        }
        Ok(())
    }),
    (
        "plain bracket searches agree with the general matcher",
        |n| {
            let lines = ["{", "[]a()b(界) [c{d}]", "([)] x [((y] z", "{[[]]}", "}"];
            n.buffer(&lines, "")?;
            let snapshot = || -> Result<Vec<_>> {
                let mut out = Vec::new();
                for (i, line) in lines.iter().enumerate() {
                    for (col, _) in line.char_indices() {
                        n.at(i + 1, col + 1)?;
                        for count in 1..=3 {
                            let result: Option<[Table; 2]> =
                                n.m.call_function("get_surrounding_at", (count, false))?;
                            let pos = |d: Table| -> Result<[usize; 2]> {
                                Ok([d.get("lnum")?, d.get("cnum")?])
                            };
                            let pair = match result {
                                Some([a, b]) => Some([pos(a)?, pos(b)?]),
                                None => None,
                            };
                            out.push((i, col, count, pair));
                        }
                    }
                }
                Ok(out)
            };
            let plain = snapshot()?;
            // Adding keyword rules forces the mixed search, which can
            // still rule out a bracket type after a failed forward scan.
            n.b.set("match_words", "A:Z")?;
            check!(snapshot()?, plain);
            // A raw skip expression forces the general engine at every byte.
            n.b.set("match_skip", "0")?;
            for (actual, expected) in plain.into_iter().zip(snapshot()?) {
                check!(actual, expected);
            }
            Ok(())
        },
    ),
    (
        "a buffer edit in a skip predicate invalidates the pending match and operator",
        |n| {
            n.buffer(&["(x) tail"], "")?;
            let api = n.api.clone();
            n.lua.globals().set(
                "MatchupEdit",
                n.lua.create_function(move |_, ()| {
                    api.call_function::<()>("nvim_set_current_line", "updated text")?;
                    Ok(false)
                })?,
            )?;
            n.b.set("match_skip", "col('.') == 3 && v:lua.MatchupEdit()")?;
            let result: Option<Table> = n.m.call_function("get_matching_at", (1, 1, false))?;
            check!(
                n.api.call_function::<String>("nvim_get_current_line", ())?,
                "updated text"
            );
            check!(result.is_none());
            n.replace(0, 1, &["(x) tail"])?;
            n.keys("d%")?;
            n.lua.globals().set("MatchupEdit", mlua::Value::Nil)?;
            check!(
                n.api.call_function::<String>("nvim_get_current_line", ())?,
                "updated text"
            );
            check!(n.func::<String>("mode", ())?, "n");
            Ok(())
        },
    ),
    (
        "manual syntax definitions affect matching without syntax on",
        |n| {
            n.buffer(&["()()"], "")?;
            n.b.set("match_skip", "s:Comment")?;
            n.matching(1, 1, &[("(", 1, 1), (")", 1, 2)])?;
            n.cmd(r"syntax match MyComment /\%2c)(/")?;
            n.matching(1, 1, &[("(", 1, 1), (")", 1, 4)])?;
            n.cmd("syntax clear")?;
            n.matching(1, 1, &[("(", 1, 1), (")", 1, 2)])
        },
    ),
    (
        "syntax constraints use whole group names and signed offsets",
        |n| {
            n.buffer(&["A A A"], "")?;
            n.cmd(r"syntax match Mark /\%3cA/")?;
            for (spec, col, yes) in [
                ("Mark", 1, false),
                ("Mark", 3, true),
                ("Mar", 3, false),
                ("!Mark;-2", 5, false),
                ("!Mark;-2", 3, true),
            ] {
                n.b.set("match_words", format!(r"A\g{{syn;{spec}}}:Z"))?;
                check!(n.get("current", "both_all", 1, col, 0)?.is_some(), yes);
            }
            Ok(())
        },
    ),
    (
        "an unpaired inner tag cannot rule out a different captured name",
        |n| {
            n.buffer(&["<a>", "<b>", "target", "</a>"], "")?;
            n.b.set("match_words", r"<\(\a\+\)>:</\1>")?;
            n.at(3, 1)?;
            for _ in 0..2 {
                check!(n.surrounding(1, false)?, Some([1, 4]));
            }
            n.replace(3, 4, &["</b>"])?;
            check!(n.surrounding(1, false)?, Some([2, 4]));
            Ok(())
        },
    ),
    (
        "cached sibling ends preserve counts, sections and edits",
        |n| {
            n.buffer(&["{", "A", "x", "M", "text", "Z", "next", "}"], "")?;
            n.b.set("match_words", "A:M:Z")?;
            for _ in 0..2 {
                n.at(7, 1)?;
                check!(n.surrounding(1, false)?, Some([1, 8]));
                n.at(6, 1)?;
                check!(n.surrounding(1, true)?, Some([4, 6]));
                check!(n.surrounding(1, false)?, Some([2, 6]));
                n.at(3, 1)?;
                check!(n.surrounding(1, true)?, Some([2, 4]));
                check!(n.surrounding(2, false)?, Some([1, 8]));
            }
            for end in ["?", "Z", "?"] {
                n.replace(5, 6, &[end])?;
                let expected = if end == "Z" { [2, 6] } else { [1, 8] };
                for _ in 0..2 {
                    check!(n.surrounding(1, false)?, Some(expected));
                }
            }
            Ok(())
        },
    ),
    ("capture groups stay local to each match", |n| {
        n.buffer(&["<a><b>text</b></a>", "<long>text</long>"], "")?;
        n.b.set("match_words", r"<\(\a\+\)>:</\1>")?;
        for col in [1, 15] {
            n.matching(1, col, &[("<a>", 1, 1), ("</a>", 1, 15)])?;
        }
        n.matching(1, 11, &[("<b>", 1, 4), ("</b>", 1, 11)])?;
        n.matching(2, 1, &[("<long>", 2, 1), ("</long>", 2, 11)])
    }),
    (
        "local and enclosing searches have separate cache entries",
        |n| {
            n.buffer(&["if", "  x", "else", "  y", "endif"], "")?;
            n.b.set("match_words", r"\<if\>:\<else\>:\<endif\>")?;
            n.at(4, 3)?;
            check!(n.surrounding(1, false)?, Some([1, 5]));
            check!(n.surrounding(1, true)?, Some([3, 5]));
            check!(n.surrounding(1, false)?, Some([1, 5]));
            Ok(())
        },
    ),
    (
        "changing patterns without editing invalidates surrounding results",
        |n| {
            n.buffer(&["A", "B", "here", "Y", "Z"], "")?;
            n.at(3, 1)?;
            for (words, pair) in [("A:Z", [1, 5]), ("B:Y", [2, 4])] {
                n.b.set("match_words", words)?;
                check!(n.surrounding(1, false)?, Some(pair));
            }
            Ok(())
        },
    ),
    ("buffer overrides take effect after FileType", |n| {
        n.buffer(&["A", "target", "Z"], "lua")?;
        n.at(2, 1)?;
        let config = || n.m.call_function::<Table>("buffer_config", ());
        let initial: String = config()?.get("match_words")?;
        let base: Option<String> = n.b.get("match_words")?;
        check!(initial.contains(r"--\["), true);
        check!(n.surrounding(1, false)?, None);
        n.b.set("match_words", "A:Z")?;
        check!(config()?.get::<String>("match_words")?, "A:Z");
        check!(n.surrounding(1, false)?, Some([1, 3]));
        n.b.set("match_words", base)?;
        check!(config()?.get::<String>("match_words")?, initial);
        check!(n.surrounding(1, false)?, None);

        n.buffer(&["(x) (y)"], "vim")?;
        n.matching(1, 1, &[("(", 1, 1), (")", 1, 3)])?;
        n.b.set("match_skip", "col('.') == 3 || col('.') == 5")?;
        check!(
            config()?.get::<String>("match_skip")?,
            n.b.get::<String>("match_skip")?
        );
        n.matching(1, 1, &[("(", 1, 1), (")", 1, 7)])
    }),
    (
        "dynamic match_words uses the right buffer and restores the cursor",
        |n| {
            for (open, close) in [("A", "Z"), ("C", "D")] {
                n.buffer(&[open, "B", "Y", close], "")?;
                n.b.set("pairs", [format!("{open}:{close}"), "B:Y".into()])?;
                n.b.set(
                    "match_words",
                    "get(getbufvar(bufnr(), 'pairs'),line('.')-1) . repeat('',cursor(3,1))",
                )?;
                for (line, word) in [(1, open), (2, "B")] {
                    n.at(line, 1)?;
                    let d: Table =
                        n.m.call_function("get_delim", ("current", "open", n.lua.create_table()?))?;
                    check!(d.get::<String>("match")?, word);
                    check!(n.cursor()?, [line, 0]);
                }
            }
            Ok(())
        },
    ),
    (
        "repeated reads preserve buffer variables and options",
        |n| {
            n.buffer(&["A Z"], "")?;
            n.b.set("match_skip", "r:^xx")?;
            n.b.set("match_words", "A:Z")?;
            let opts = || -> Result<[String; 4]> {
                Ok([
                    n.b.get("match_skip")?,
                    n.b.get("match_words")?,
                    n.bo.get("matchpairs")?,
                    n.bo.get("iskeyword")?,
                ])
            };
            let before = opts()?;
            for _ in 0..100 {
                n.matching(1, 1, &[("A", 1, 1), ("Z", 1, 3)])?;
                check!(opts()?, before);
            }
            Ok(())
        },
    ),
    (
        "reapplying C++ template rules preserves the other buffer-local pairs",
        |n| {
            let prefs = dict!(n, "cpp" => dict!(n, "template" => true));
            n.m.call_function::<()>("setup", dict!(n, "matchpref" => prefs))?;
            n.buffer(&["(x)"], "cpp")?;
            // Neovim 0.13+ returns a structured list from this option write.
            for _ in 0..3 {
                n.bo.set("matchpairs", "(:),<:>,「:」")?;
                n.m.call_function::<()>("apply_ftplugin", ())?;
                check!(n.bo.get::<String>("matchpairs")?, "(:),「:」");
            }
            Ok(())
        },
    ),
];

const MOTIONS: &[Case] = &[
    ("multibyte motion and operator endpoints", |n| {
        n.setup(false, false)?;
        n.buffer(&["「", "value", "」", "after"], "")?;
        n.bo.set("matchpairs", "「:」")?;
        n.m.call_function::<()>("motion_matching", (0, 1))?;
        check!(n.cursor()?, [3, 0]);
        n.m.call_function::<()>("motion_matching", (0, 0))?;
        check!(n.cursor()?, [1, 0]);
        n.keys("d%")?;
        let lines: Vec<String> = n
            .api
            .call_function("nvim_buf_get_lines", (0, 0, -1, false))?;
        check!(lines, ["after"]);
        Ok(())
    }),
    ("failed operators preserve text and undo history", |n| {
        for keys in ["d%", "dv%", "dV%", "c%", "di%", "da%", "ci%", "ca%", "y%"] {
            n.buffer(&["plain text", "second line"], "")?;
            n.at(1, 2)?;
            n.bo.set("undolevels", n.bo.get::<i64>("undolevels")?)?;
            let seq = || n.func::<Table>("undotree", ())?.get::<i64>("seq_cur");
            let before = seq()?;
            n.keys(keys)?;
            check!(n.func::<String>("mode", ())?, "n");
            check!(
                n.api.call_function::<String>("nvim_get_current_line", ())?,
                "plain text"
            );
            check!(seq()?, before);
        }
        Ok(())
    }),
    (
        "middle keywords require both endpoints before an operator can act",
        |n| {
            n.setup(false, false)?;
            for (line, col) in [("M M M Z", 1), ("A M M M", 7), ("M M M", 3)] {
                n.buffer(&[line], "")?;
                n.b.set("match_words", "A:M:Z")?;
                n.matching(1, col, &[])?;
                for keys in ["d%", "dg%"] {
                    n.at(1, col)?;
                    n.keys(keys)?;
                    check!(n.func::<String>("mode", ())?, "n");
                    check!(
                        n.api.call_function::<String>("nvim_get_current_line", ())?,
                        line
                    );
                    check!(n.cursor()?, [1, col - 1]);
                }
            }
            Ok(())
        },
    ),
    ("forced motion, visual and operator text objects", |n| {
        for (keys, col, expected) in [
            ("d%", 1, " tail"),
            ("dv%", 1, ") tail"),
            ("vi%d", 2, "() tail"),
            ("va%d", 2, " tail"),
            ("di%", 2, "() tail"),
            ("ci%X\x1b", 2, "(X) tail"),
        ] {
            n.buffer(&["(abc) tail"], "")?;
            n.at(1, col)?;
            n.keys(keys)?;
            check!(
                n.api.call_function::<String>("nvim_get_current_line", ())?,
                expected
            );
        }
        Ok(())
    }),
    (
        "exclusive operators preserve column-one closes in both directions",
        |n| {
            let opts: Table = n.vim.get("o")?;
            let saved: String = opts.get("selection")?;
            for selection in ["inclusive", "exclusive", "old"] {
                opts.set("selection", selection)?;
                for (prefix, expected, regtype) in [
                    ("", vec![") tail"], "V"),
                    ("before ", vec!["before ", ") tail"], "v"),
                ] {
                    for backwards in [false, true] {
                        let opener = format!("{prefix}(");
                        n.buffer(&[opener.as_str(), "界", ") tail"], "")?;
                        if backwards {
                            n.at(3, 1)?
                        } else {
                            n.at(1, opener.len())?
                        }
                        n.keys("dv%")?;
                        let lines: Vec<String> = n
                            .api
                            .call_function("nvim_buf_get_lines", (0, 0, -1, false))?;
                        check!(lines, expected);
                        check!(n.func::<String>("getregtype", ())?, regtype);
                    }
                }
            }
            opts.set("selection", saved)?;
            Ok(())
        },
    ),
    (
        "around object keeps text before a multiline opening delimiter",
        |n| {
            n.buffer(&["pre (", "x", "          )", "after"], "")?;
            n.at(2, 1)?;
            n.keys("da%")?;
            let lines: Vec<String> = n
                .api
                .call_function("nvim_buf_get_lines", (0, 0, -1, false))?;
            check!(lines, ["pre ", "after"]);
            Ok(())
        },
    ),
    (
        "inner object treats multibyte content as text at column one",
        |n| {
            n.buffer(&["(", "界", ")", "after"], "")?;
            n.at(2, 1)?;
            n.keys("di%")?;
            let lines: Vec<String> = n
                .api
                .call_function("nvim_buf_get_lines", (0, 0, -1, false))?;
            check!(lines, ["(", ")", "after"]);
            check!(n.func::<String>("getreg", ())?, "界\n");
            Ok(())
        },
    ),
    (
        "exclusive text objects include the last multibyte character",
        |n| {
            let opts: Table = n.vim.get("o")?;
            let saved: String = opts.get("selection")?;
            opts.set("selection", "exclusive")?;
            n.buffer(&["「値」"], "")?;
            n.bo.set("matchpairs", "「:」")?;
            n.at(1, 4)?;
            n.keys("da%")?;
            opts.set("selection", saved)?;
            check!(
                n.api.call_function::<String>("nvim_get_current_line", ())?,
                ""
            );
            Ok(())
        },
    ),
    (
        "empty inner objects preserve delimiters and register contents",
        |n| {
            for (keys, expected) in [
                ("di%", "pre () tail"),
                ("vi%d", "pre () tail"),
                ("dVi%", "pre () tail"),
                ("ci%X\x1b", "pre (X) tail"),
                ("di%iX\x1b", "pre (X) tail"),
            ] {
                n.buffer(&["pre () tail"], "")?;
                n.at(1, 5)?;
                n.func::<i64>("setreg", ("z", "unchanged"))?;
                n.keys(&format!("\"z{keys}"))?;
                check!(
                    n.api.call_function::<String>("nvim_get_current_line", ())?,
                    expected
                );
                check!(n.func::<String>("getreg", "z")?, "unchanged");
            }
            Ok(())
        },
    ),
    (
        "whole-line delete and empty inner lines respect every selection mode",
        |n| {
            let opts: Table = n.vim.get("o")?;
            let saved: String = opts.get("selection")?;
            for selection in ["inclusive", "exclusive", "old"] {
                for (keys, expected) in [
                    ("d%", vec!["before"]),
                    ("da%", vec!["before"]),
                    ("di%", vec!["before", "   (", "  )"]),
                ] {
                    opts.set("selection", selection)?;
                    n.buffer(&["before", "   (", "", "  )"], "")?;
                    n.at(2, 4)?;
                    n.keys(keys)?;
                    opts.set("selection", saved.clone())?;
                    let lines: Vec<String> = n
                        .api
                        .call_function("nvim_buf_get_lines", (0, 0, -1, false))?;
                    check!(lines, expected);
                    check!(n.func::<String>("getregtype", ())?, "V");
                }
            }
            Ok(())
        },
    ),
    ("large motion counts wrap over siblings", |n| {
        n.buffer(&["A B C"], "")?;
        n.b.set("match_words", "A:B:C")?;
        n.keys("999999998g%")?;
        check!(n.cursor()?, [1, 2]);
        n.keys("999999999g%")?;
        check!(n.cursor()?, [1, 2]);
        Ok(())
    }),
    ("counted jump inside advances past each opener", |n| {
        n.buffer(&["(a) (b) (c)"], "")?;
        n.keys("3z%")?;
        check!(n.cursor()?, [1, 9]);
        Ok(())
    }),
    (
        "counted previous jumps visit distinct earlier interiors",
        |n| {
            n.cmd("nmap Z% <Plug>(matchup-Z%)")?;
            let result = (|| {
                n.buffer(&["(a) (b) (c) tail"], "")?;
                for (start, keys, expected) in [
                    (14, "Z%", 10),
                    (14, "2Z%", 6),
                    (14, "3Z%", 2),
                    (14, "4Z%", 14),
                    (10, "Z%", 6),
                    (9, "2Z%", 2),
                    (2, "Z%", 2),
                    (1, "Z%", 1),
                ] {
                    n.at(1, start)?;
                    n.keys(keys)?;
                    check!(n.cursor()?, [1, expected - 1]);
                }
                n.buffer(&["「", "  界」", "「", "   x」"], "")?;
                n.bo.set("matchpairs", "「:」")?;
                n.at(4, 4)?;
                n.keys("Z%")?;
                check!(n.cursor()?, [2, 2]);
                Ok(())
            })();
            n.cmd("nunmap Z%")?;
            result
        },
    ),
    (
        "a counted operator that wraps to its seed leaves text intact",
        |n| {
            for keys in ["d2%", "d2g%", "dV2%", "c2%"] {
                n.buffer(&["(abc) tail"], "")?;
                n.keys(keys)?;
                check!(
                    n.api.call_function::<String>("nvim_get_current_line", ())?,
                    "(abc) tail"
                );
                check!(n.func::<String>("mode", ())?, "n");
            }
            Ok(())
        },
    ),
    ("HTML objects use complete tags in both engines", |n| {
        for ts in [false, true] {
            n.setup(ts, false)?;
            let line = r#"pre <my-tag title="x>y">世界</my-tag> tail"#;
            let tag = line.find('<').unwrap() + 1;
            let content = line.find('世').unwrap() + 1;
            let closing = line.find("</").unwrap() + 1;
            for (keys, col, expected) in [
                ("di%", content, r#"pre <my-tag title="x>y"></my-tag> tail"#),
                (
                    "ci%X\x1b",
                    closing + 3,
                    r#"pre <my-tag title="x>y">X</my-tag> tail"#,
                ),
                ("vi%d", tag + 1, r#"pre <my-tag title="x>y"></my-tag> tail"#),
                ("da%", tag, "pre  tail"),
                ("va%d", closing, "pre  tail"),
            ] {
                n.buffer(&[line], "html")?;
                check!(n.current(1, tag + 1)?.get::<i64>("set")? < 0, ts);
                n.at(1, col)?;
                n.keys(keys)?;
                check!(
                    n.api.call_function::<String>("nvim_get_current_line", ())?,
                    expected
                );
            }
            n.buffer(&["<div><a></a></div>"], "html")?;
            n.at(1, 7)?;
            n.keys("ci%X\x1b")?;
            check!(
                n.api.call_function::<String>("nvim_get_current_line", ())?,
                "<div><a>X</a></div>"
            );
            n.buffer(&["<a", "  href='url'>", "value", "</a>", "after"], "html")?;
            n.at(3, 3)?;
            n.keys("di%")?;
            let actual: Vec<String> = n
                .api
                .call_function("nvim_buf_get_lines", (0, 0, -1, false))?;
            check!(actual, ["<a", "  href='url'>", "</a>", "after"]);
        }
        Ok(())
    }),
];

const TREESITTER: &[Case] = &[
    (
        "HTML selections include self-closing and split end tags",
        |n| {
            n.setup(true, false)?;
            for col in [6, 7, 10] {
                n.buffer(&["<div><img alt='xyz' /></div> tail"], "html")?;
                n.at(1, col)?;
                n.keys("da%")?;
                check!(
                    n.api.call_function::<String>("nvim_get_current_line", ())?,
                    "<div></div> tail"
                );
            }
            for (keys, expected) in [
                ("di%", vec!["<section>", "</section", "> tail"]),
                ("ci%X\x1b", vec!["<section>", "X", "</section", "> tail"]),
                ("da%", vec![" tail"]),
            ] {
                n.buffer(&["<section>", "hello", "</section", "> tail"], "html")?;
                n.at(1, 3)?;
                n.keys(keys)?;
                let actual: Vec<String> = n
                    .api
                    .call_function("nvim_buf_get_lines", (0, 0, -1, false))?;
                check!(actual, expected);
            }
            Ok(())
        },
    ),
    ("incomplete named tags cannot consume unrelated text", |n| {
        n.setup(true, false)?;
        for line in ["<div>body", "<div>body</bad> tail"] {
            n.buffer(&[line], "html")?;
            for col in [1, 3] {
                for keys in ["di%", "da%", "ci%"] {
                    n.at(1, col)?;
                    n.keys(keys)?;
                    check!(
                        n.api.call_function::<String>("nvim_get_current_line", ())?,
                        line
                    );
                    check!(n.func::<String>("mode", ())?, "n");
                }
            }
        }
        Ok(())
    }),
    ("a virtual end alone is not a target for an operator", |n| {
        n.setup(true, false)?;
        let lines = ["def foo():", "    pass"];
        n.buffer(&lines, "python")?;
        check!(n.current(1, 1)?.get::<i64>("set")? < 0);
        n.matching(1, 1, &[("def", 1, 1), ("", 2, 9)])?;
        for keys in ["d%", "dg%", "c%", "y%"] {
            n.keys(keys)?;
            let actual: Vec<String> = n
                .api
                .call_function("nvim_buf_get_lines", (0, 0, -1, false))?;
            check!(actual, lines);
            check!(n.func::<String>("mode", ())?, "n");
        }
        Ok(())
    }),
    (
        "virtual closes bound selections without consuming following code",
        |n| {
            n.setup(true, false)?;
            n.buffer(&["def foo():", "    pass", "after()"], "python")?;
            n.at(2, 5)?;
            check!(n.surrounding(1, true)?, Some([1, 2]));
            n.keys("da%")?;
            let actual: Vec<String> = n
                .api
                .call_function("nvim_buf_get_lines", (0, 0, -1, false))?;
            check!(actual, ["after()"]);
            n.buffer(&["if x: f(2); g(3)", "after()"], "python")?;
            n.at(1, 1)?;
            n.keys("da%")?;
            check!(
                n.api.call_function::<String>("nvim_get_current_line", ())?,
                ""
            );
            Ok(())
        },
    ),
    (
        "classic brackets bound Tree-sitter searches without hiding closer scopes",
        |n| {
            n.setup(true, false)?;
            let mut lines = vec!["        f(x),"; 505];
            lines[0] = "def outer():";
            lines[1] = "    value = [";
            lines[502] = "        target";
            lines[503] = "    ]";
            lines[504] = "    return value";
            n.buffer(&lines, "python")?;
            check!(n.current(1, 1)?.get::<i64>("set")? < 0);
            n.at(503, 9)?;
            check!(n.surrounding(1, false)?, Some([2, 504]));
            n.cmd("syntax enable")?;
            let with_syntax = n.surrounding(1, false)?;
            n.cmd("syntax off")?;
            check!(with_syntax, Some([2, 504]));
            n.buffer(
                &["function f()", "  if ok then", "    g(x)", "  end", "end"],
                "lua",
            )?;
            n.at(3, 7)?;
            let [open, _]: [Table; 2] = n.m.call_function("get_surrounding_at", (1, false))?;
            check!(open.get::<i64>("set")? < 0);
            check!(open.get::<String>("match")?, "(");
            check!(n.surrounding(2, false)?, Some([2, 4]));
            check!(n.surrounding(3, false)?, Some([1, 5]));
            Ok(())
        },
    ),
    (
        "enclosing searches track grammar switches and successive edits",
        |n| {
            n.setup(true, false)?;
            n.buffer(&["f(x)"], "lua")?;
            for (ft, tree) in [("lua", true), ("python", false), ("lua", true)] {
                n.bo.set("filetype", ft)?;
                n.at(1, 3)?;
                let [a, b]: [Table; 2] = n.m.call_function("get_surrounding_at", (1, false))?;
                check!(a.get::<i64>("set")? < 0, tree);
                check!(b.get::<usize>("cnum")?, 4);
            }
            for text in ["f(x)", "f(xxx)", "f(xxx)", "f(x)"] {
                n.replace(0, 1, &[text])?;
                n.at(1, 3)?;
                let [a, b]: [Table; 2] = n.m.call_function("get_surrounding_at", (1, false))?;
                check!(a.get::<i64>("set")? < 0);
                check!(b.get::<usize>("cnum")?, text.len());
            }
            Ok(())
        },
    ),
    (
        "prefix skip changes take effect across classic and Tree-sitter searches",
        |n| {
            n.setup(true, false)?;
            let mut lines = vec!["    f(x)"; 64];
            lines[0] = "def outer():";
            lines.extend([
                "    value = [",
                "        skip(x),",
                "        target",
                "    ]",
                "    return value",
            ]);
            n.buffer(&lines, "python")?;
            n.cmd("syntax match TestComment /skip/")?;
            n.at(67, 9)?;
            for (skip, prev, enclosing) in [
                ("r:skip", "[", [65, 68]),
                ("r:^##", "(", [65, 68]),
                ("r:value", "(", [1, 69]),
                ("r:skip", "[", [65, 68]),
            ] {
                n.b.set("match_skip", skip)?;
                check!(
                    n.require("prev", "open", 67, 9, 0)?
                        .get::<String>("match")?,
                    prev
                );
                for _ in 0..2 {
                    check!(n.surrounding(1, false)?, Some(enclosing));
                }
            }
            check!(n.get("prev", "open", 67, 9, 1)?.is_none());
            n.cmd("syntax clear")
        },
    ),
    (
        "Tree-sitter wins equal positions across query blocks in both directions",
        |n| {
            n.setup(true, false)?;
            let mut lines = vec![""; 130];
            lines[64] = "f(x)";
            lines[127] = "g(y)";
            n.buffer(&lines, "lua")?;
            for (dir, side, from, row, col) in
                [("next", "open", 64, 65, 2), ("prev", "close", 129, 128, 4)]
            {
                let hit = n.require(dir, side, from, 1, 1)?;
                check!(hit.get::<i64>("set")? < 0);
                check!(hit.get::<usize>("lnum")?, row);
                check!(hit.get::<usize>("cnum")?, col);
            }
            Ok(())
        },
    ),
    (
        "dense Tree-sitter calls retain the exact sibling, side and byte column",
        |n| {
            n.setup(true, false)?;
            let call = "f('界'); ";
            n.buffer(&[call.repeat(200)], "lua")?;
            for i in [0, 1, 98, 100, 199] {
                let col = i * call.len() + 2;
                check!(n.current(1, col)?.get::<i64>("set")? < 0);
                let pair = &[("(", 1, col), (")", 1, col + 6)];
                n.matching(1, col, pair)?;
                n.matching(1, col + 6, pair)?;
                n.matching(1, col + 1, &[("'", 1, col + 1), ("'", 1, col + 5)])?;
                check!(
                    n.require("next", "close", 1, col, 1)?
                        .get::<usize>("cnum")?,
                    col + 5
                );
                check!(
                    n.require("prev", "open", 1, col + 6, 1)?
                        .get::<usize>("cnum")?,
                    col + 1
                );
            }
            Ok(())
        },
    ),
    (
        "nested scopes, sibling returns and query window boundaries",
        |n| {
            n.setup(true, false)?;
            let mut lines = vec![""; 160];
            lines[62] = "function outer(x)";
            lines[64] = "  if x then return x end";
            lines[66] = "  local function inner()";
            lines[69] = "    return 42";
            lines[128] = "  end";
            lines[137] = "  return inner()";
            lines[139] = "end";
            n.buffer(&lines, "lua")?;
            check!(n.current(63, 1)?.get::<i64>("set")? < 0);
            let outer = &[
                ("function", 63, 1),
                ("return", 65, 13),
                ("return", 138, 3),
                ("end", 140, 1),
            ];
            let inner = &[("function", 67, 9), ("return", 70, 5), ("end", 129, 3)];
            for &(_, line, col) in outer {
                n.matching(line, col, outer)?;
                n.matching(129, 3, inner)?;
            }
            n.matching(70, 5, inner)
        },
    ),
    (
        "incremental UTF-8 edits, multi-line inserts and undo",
        |n| {
            n.buffer(&["function f()", r#"  return "┐""#, "end"], "lua")?;
            let pair = &[("function", 1, 1), ("return", 2, 3), ("end", 3, 1)];
            n.matching(1, 1, pair)?;
            for text in ["│", "─", "一", "😊", "é"] {
                n.replace(1, 2, &[format!(r#"  return "{text}""#)])?;
                n.matching(2, 10, &[("\"", 2, 10), ("\"", 2, 11 + text.len())])?;
            }
            n.replace(1, 1, &["  -- inserted", ""])?;
            n.matching(1, 1, &[("function", 1, 1), ("return", 4, 3), ("end", 5, 1)])?;
            n.replace::<&str>(1, 3, &[])?;
            n.matching(3, 1, pair)?;
            n.bo.set("undolevels", n.bo.get::<i64>("undolevels")?)?;
            n.cmd("normal! ggO-- new line")?;
            n.matching(2, 1, &[("function", 2, 1), ("return", 3, 3), ("end", 4, 1)])?;
            n.cmd("silent undo")?;
            n.matching(1, 1, pair)
        },
    ),
    (
        "directional searches and edits across distant Tree-sitter query windows",
        |n| {
            let mut lines = vec![""; 330];
            lines[1] = "if ok then";
            lines[254] = "end";
            n.buffer(&lines, "lua")?;
            let pair = &[("if", 2, 1), ("end", 255, 1)];
            check!(n.current(2, 1)?.get::<i64>("set")? < 0);
            n.matching(2, 1, pair)?;
            for (dir, side, start, target) in [("next", "close", 3, 255), ("prev", "open", 254, 2)]
            {
                check!(n.get(dir, side, start, 1, 251)?.is_none());
                check!(
                    n.require(dir, side, start, 1, 252)?.get::<usize>("lnum")?,
                    target
                );
            }
            n.replace(124, 124, &["-- 界", "  if y then", "  end"])?;
            n.matching(126, 3, &[("if", 126, 3), ("end", 127, 3)])?;
            n.matching(258, 1, &[("if", 2, 1), ("end", 258, 1)])?;
            n.replace::<&str>(124, 127, &[])?;
            n.matching(2, 1, pair)?;
            // Move both tokens without an intervening lookup. The last
            // notification alone would leave the opening token stale.
            n.replace(1, 2, &["  if ok then"])?;
            n.replace(254, 255, &["  end"])?;
            let moved = &[("if", 2, 3), ("end", 255, 3)];
            n.matching(255, 3, moved)?;
            n.m.call_function::<()>("reload", ())?;
            n.matching(2, 3, moved)?;
            n.replace(254, 255, &["  end"])?;
            n.matching(255, 3, moved)?;
            n.bo.set("undolevels", n.bo.get::<i64>("undolevels")?)?;
            n.replace(0, 0, &["-- 前", ""])?;
            n.matching(4, 3, &[("if", 4, 3), ("end", 257, 3)])?;
            n.cmd("silent undo")?;
            n.matching(2, 3, moved)?;
            n.replace(330, 330, &["do", "end"])?;
            n.matching(331, 1, &[("do", 331, 1), ("end", 332, 1)])
        },
    ),
    (
        "changing filetype without editing selects a new grammar",
        |n| {
            n.buffer(&["function f()", "end"], "c")?;
            let tick = n.b.get::<i64>("changedtick")?;
            n.get("current", "both_all", 1, 1, 0)?;
            for filetype in ["lua.test", "lua"] {
                n.bo.set("filetype", filetype)?;
                check!(n.b.get::<i64>("changedtick")?, tick);
                check!(n.current(1, 1)?.get::<i64>("set")? < 0);
                n.matching(1, 1, &[("function", 1, 1), ("end", 2, 1)])?;
            }
            Ok(())
        },
    ),
    (
        "Tree-sitter navigation honors explicit search distances",
        |n| {
            n.buffer(&["if x then", "  x = y", "  y = z", "end"], "lua")?;
            for (dir, side, l, end) in [("next", "close", 1, 4), ("prev", "open", 4, 1)] {
                check!(n.get(dir, side, l, 1, 2)?.is_none());
                check!(n.require(dir, side, l, 1, 3)?.get::<usize>("lnum")?, end);
            }
            Ok(())
        },
    ),
    (
        "insert-mode lookups use the preceding delimiter in both engines",
        |n| {
            n.buffer(&["if ok then", "end"], "lua")?;
            let insert = |l, c| -> Result<Option<Table>> {
                n.m.call_function(
                    "get_delim",
                    (
                        "current",
                        "both_all",
                        dict!(n, "lnum" => l, "cnum" => c, "insertmode" => true),
                    ),
                )
            };
            for ts in [false, true] {
                n.setup(ts, false)?;
                check!(insert(1, 1)?.is_none());
                for (l, c, token) in [(1, 3, "if"), (2, 4, "end")] {
                    let d =
                        insert(l, c)?.ok_or_else(|| Error::runtime(format!("missing {token}")))?;
                    check!(d.get::<String>("match")?, token);
                    check!(d.get::<i64>("set")? < 0, ts);
                }
            }
            Ok(())
        },
    ),
    (
        "directional Markdown searches respect distance across paragraphs",
        |n| {
            let mut rows = vec![String::new(); 500];
            for i in (0..rows.len()).step_by(2) {
                rows[i] = format!("paragraph {i}");
            }
            rows[0] = "*first*".into();
            rows[302] = "*last*".into();
            n.buffer(&rows, "markdown")?;
            for (dir, side, from, to) in [("next", "open", 3, 303), ("prev", "close", 301, 1)] {
                for distance in [2, 90, 299] {
                    check!(n.get(dir, side, from, 1, distance)?.is_none());
                }
                let d = n.require(dir, side, from, 1, 300)?;
                check!(d.get::<usize>("lnum")?, to);
                check!(d.get::<String>("match")?, "*");
            }
            Ok(())
        },
    ),
    (
        "Markdown boundaries, inline markup and fenced language scopes",
        |n| {
            n.buffer(
                &[
                    "# Title",
                    "Some *text* here.",
                    "",
                    "```lua",
                    r#"if ok then print("λ") end"#,
                    "```",
                    "",
                    "```unknown_grammar",
                    "plain",
                    "```",
                ],
                "markdown",
            )?;
            check!(n.current(4, 1)?.get::<i64>("set")? < 0);
            let fence = &[("```", 4, 1), ("```", 6, 1)];
            n.matching(4, 1, fence)?;
            for col in 1..=3 {
                n.matching(6, col, fence)?;
            }
            n.matching(5, 1, &[("if", 5, 1), ("end", 5, 24)])?;
            n.matching(8, 1, &[("```", 8, 1), ("```", 10, 1)])?;
            n.matching(2, 6, &[("*", 2, 6), ("*", 2, 11)])?;
            check!(
                n.require("next", "open", 1, 3, 0)?.get::<String>("match")?,
                "*"
            );
            n.replace(4, 5, &["do", "end"])?;
            let block = &[("do", 5, 1), ("end", 6, 1)];
            n.matching(5, 1, block)?;
            n.matching(4, 1, &[("```", 4, 1), ("```", 7, 1)])?;
            n.configure(
                dict!(n, "enable"=>true, "disabled"=>["lua"]),
                dict!(n,"enable"=>false),
            )?;
            check!(n.get("current", "both_all", 5, 1, 0)?.is_none());
            for col in 1..=3 {
                n.matching(7, col, &[("```", 4, 1), ("```", 7, 1)])?;
            }
            n.setup(true, false)?;
            n.matching(6, 1, block)
        },
    ),
    (
        "language, quote and file size limits after reconfiguration",
        |n| {
            n.buffer(&["function f()", r#"  return "abc""#, "end"], "lua")?;
            let ts = |l, c| -> Result<bool> { Ok(n.current(l, c)?.get::<i64>("set")? < 0) };
            check!(ts(1, 1)? && ts(2, 10)?);
            let configure = |opts| n.configure(opts, dict!(n,"enable"=>false));
            configure(dict!(n,"enable"=>true, "enable_quotes"=>false))?;
            check!(n.get("current", "both_all", 2, 10, 0)?.is_none());
            check!(ts(1, 1)?);
            configure(dict!(n,"enable"=>true,"disabled"=>["lua"]))?;
            check!(!ts(1, 1)?);
            configure(dict!(n,"enable"=>true,"max_lines"=>2))?;
            check!(!ts(1, 1)?);
            n.setup(true, false)?;
            check!(ts(1, 1)? && ts(2, 10)?);
            n.m.call_function::<()>("setup", ())?;
            check!(ts(1, 1)?, n.func::<i64>("has", "nvim-0.11.2")? == 1);
            Ok(())
        },
    ),
];

fn timer_ids(n: &Editor) -> Result<std::collections::BTreeSet<i64>> {
    n.func::<Vec<Table>>("timer_info", ())?
        .into_iter()
        .map(|t| t.get("id"))
        .collect()
}

fn wait_for_marks(n: &Editor, count: usize) -> Result<()> {
    n.lua.scope(|scope| {
        let ready = scope.create_function(|_, ()| Ok(n.marks()?.len() == count))?;
        check!(n.vim.call_function::<bool>("wait", (1000, ready, 5))?);
        Ok(())
    })
}

const HIGHLIGHT: &[Case] = &[
    (
        "completion visibility checks avoid loading plugins and tolerate errors",
        |n| {
            n.configure(
                dict!(n, "enable" => false),
                dict!(n, "enable" => true, "pumvisible"=>false),
            )?;
            n.buffer(&["()"], "")?;
            let package: Table = n.lua.globals().get("package")?;
            let preload: Table = package.get("preload")?;
            let loaded: Table = package.get("loaded")?;
            let called = std::rc::Rc::new(std::cell::Cell::new(false));
            let flag = called.clone();
            preload.set(
                "cmp",
                n.lua.create_function(move |_, ()| {
                    flag.set(true);
                    Ok(())
                })?,
            )?;
            n.highlight(true)?;
            check!(!called.get());
            check!(n.marks()?.len(), 2);
            n.m.call_function::<()>("clear", ())?;
            let cmp = dict!(n,"visible"=>n.lua.create_function(|_,()|Ok(true))?);
            loaded.set("cmp", cmp.clone())?;
            n.highlight(true)?;
            check!(n.marks()?.len(), 0);
            cmp.set(
                "visible",
                n.lua
                    .create_function(|_, ()| Err::<bool, _>(Error::runtime("unavailable")))?,
            )?;
            n.highlight(true)?;
            check!(n.marks()?.len(), 2);
            loaded.set("cmp", mlua::Value::Nil)?;
            preload.set("cmp", mlua::Value::Nil)?;
            Ok(())
        },
    ),
    (
        "clear and enable restore highlights at an unchanged cursor",
        |n| {
            n.setup(false, true)?;
            n.buffer(&["()"], "")?;
            n.highlight(false)?;
            let marks = n.marks()?;
            check!(marks.len(), 2);
            for mark in marks {
                let details: Table = mark.get(4)?;
                check!(details.get::<Option<bool>>("undo_restore")?, Some(false));
            }
            n.m.call_function::<()>("clear", ())?;
            check!(n.marks()?.len(), 0);
            n.highlight(false)?;
            check!(n.marks()?.len(), 2);
            n.cmd("NoMatchParen")?;
            check!(n.marks()?.len(), 0);
            n.cmd("DoMatchParen")?;
            check!(n.marks()?.len(), 2);
            n.setup(false, false)?;
            check!(n.marks()?.len(), 0);
            Ok(())
        },
    ),
    (
        "highlight state follows patterns, buffer switches and file size",
        |n| {
            n.m.call_function::<()>(
                "setup",
                dict!(n,
            "treesitter"=>dict!(n,"enable"=>false),
            "matchparen"=>dict!(n,"enable"=>true),
            "max_lines"=>2),
            )?;
            let first = n.buffer(&["A Z"], "")?;
            for (words, count) in [("A:Z", 2), ("B:Y", 0), ("A:Z", 2)] {
                n.b.set("match_words", words)?;
                n.highlight(false)?;
                check!(n.marks()?.len(), count);
            }
            n.buffer(&["[]"], "")?;
            n.highlight(false)?;
            check!(n.marks()?.len(), 2);
            n.api.call_function::<()>("nvim_set_current_buf", first)?;
            n.highlight(false)?;
            check!(n.marks()?.len(), 2);
            n.replace(1, 1, &["", ""])?;
            n.highlight(false)?;
            check!(n.marks()?.len(), 0);
            check!(n.get("current", "both_all", 1, 1, 0)?.is_none());
            Ok(())
        },
    ),
    (
        "changing iskeyword refreshes a highlight without a cursor move",
        |n| {
            n.setup(false, true)?;
            n.buffer(&["if-test end"], "")?;
            n.b.set("match_words", r"\<if\>:\<end\>")?;
            for (isk, count) in [("@", 2), ("@,-", 0), ("@", 2)] {
                n.bo.set("iskeyword", isk)?;
                n.highlight(false)?;
                check!(n.marks()?.len(), count);
            }
            Ok(())
        },
    ),
    (
        "highlight follows syntax changes at a stationary cursor",
        |n| {
            n.setup(false, true)?;
            n.buffer(&["(x)"], "")?;
            for (cmd, count) in [
                ("syntax match SomeGroup /x/", 2),
                ("syntax match SomeComment /)/", 0),
                ("syntax clear SomeComment", 2),
                ("syntax clear", 2),
            ] {
                n.cmd(cmd)?;
                n.highlight(false)?;
                check!(n.marks()?.len(), count);
            }
            Ok(())
        },
    ),
    (
        "highlight retries dynamic skip expressions and respects synmaxcol",
        |n| {
            n.setup(false, true)?;
            n.buffer(&["(x)"], "")?;
            n.b.set("match_skip", "b:skip_close && col('.') == 3")?;
            for (skip, count) in [(false, 2), (true, 0), (false, 2)] {
                n.b.set("skip_close", skip)?;
                n.highlight(false)?;
                check!(n.marks()?.len(), count);
            }
            n.b.set("match_skip", "")?;
            n.at(1, 3)?;
            n.b.set("match_words", "repeat('',setbufvar(bufnr(),'reads',1))")?;
            for (limit, count) in [(0, 2), (2, 0), (3, 2)] {
                n.b.set("reads", 0)?;
                n.bo.set("synmaxcol", limit)?;
                n.highlight(false)?;
                check!(n.marks()?.len(), count);
                check!(n.b.get::<i64>("reads")?, i64::from(count > 0));
            }
            Ok(())
        },
    ),
    (
        "offscreen text respects cell width, escapes percent and restores the statusline",
        |n| {
            n.setup(false, true)?;
            let mut lines = vec![String::new(); 100];
            lines[0] = "(".to_owned();
            lines[99] = format!(") %\u{1}{}", "界".repeat(2000));
            n.buffer(&lines, "")?;
            n.wo.set("number", true)?;
            n.wo.set("relativenumber", false)?;
            n.wo.set("statusline", "original")?;
            n.at(1, 1)?;
            n.cmd("redraw")?;
            n.highlight(true)?;
            let status: String = n.wo.get("statusline")?;
            check!(status.len() < 1024);
            check!(status.contains("%%") && status.contains("^A"));
            check!(status.contains('界') && !status.contains('�'));
            let rendered: Table = n
                .api
                .call_function("nvim_eval_statusline", (status, dict!(n,"maxwidth"=>1000)))?;
            check!(
                rendered.get::<usize>("width")?
                    <= n.api.call_function::<usize>("nvim_win_get_width", 0)?
            );
            n.setup(false, false)?;
            check!(n.wo.get::<String>("statusline")?, "original");
            n.setup(false, true)?;
            n.highlight(true)?;
            check!(n.wo.get::<String>("statusline")?.contains("MatchParen"));
            n.wo.set("statusline", "external update")?;
            n.m.call_function::<()>("clear", ())?;
            check!(n.wo.get::<String>("statusline")?, "external update");
            n.wo.set("statusline", "")?;
            Ok(())
        },
    ),
    (
        "scrolling changes the offscreen preview without moving the cursor or starting a timer",
        |n| {
            n.setup(false, true)?;
            let mut lines = vec![""; 140];
            lines[39] = "(";
            lines[45] = ") preview";
            n.buffer(&lines, "")?;
            n.wo.set("statusline", "saved")?;
            let before = timer_ids(n)?;
            n.at(40, 1)?;
            n.cmd("normal! zt")?;
            n.cmd("redraw")?;
            check!(n.func::<usize>("line", "w$")? >= 46);
            n.highlight(true)?;
            check!(n.wo.get::<String>("statusline")?, "saved");
            for event in ["WinScrolled", "WinResized"] {
                n.cmd("normal! zb")?;
                n.cmd("redraw")?;
                check!(n.func::<usize>("line", "w$")? < 46);
                n.cmd(&format!("doautocmd {event}"))?;
                let sl = n.wo.get::<String>("statusline")?;
                check!(sl.contains("preview") && !sl.contains("v:lua"));
                check!(n.cursor()?, [40, 0]);
                check!(timer_ids(n)?, before);
                n.cmd("normal! zt")?;
                n.cmd("redraw")?;
                n.cmd(&format!("doautocmd {event}"))?;
                check!(n.wo.get::<String>("statusline")?, "saved");
                check!(n.cursor()?, [40, 0]);
            }
            n.wo.set("statusline", "")?;
            Ok(())
        },
    ),
    (
        "an offscreen event can clear extmarks, background and preview together",
        |n| {
            n.configure(
                dict!(n,"enable"=>false),
                dict!(n,"enable"=>true,"hi_background"=>true),
            )?;
            let mut lines = vec![""; 100];
            lines[0] = "「";
            lines[99] = "」";
            n.buffer(&lines, "")?;
            n.bo.set("matchpairs", "「:」")?;
            n.wo.set("statusline", "saved")?;
            n.cmd("redraw")?;
            let backgrounds = || -> Result<usize> {
                Ok(n.func::<Vec<Table>>("getmatches", ())?
                    .iter()
                    .filter(|m| {
                        m.get::<String>("group")
                            .is_ok_and(|name| name == "MatchBackground")
                    })
                    .count())
            };
            n.highlight(true)?;
            check!(n.marks()?.len(), 2);
            check!(backgrounds()?, 1);
            let m = n.m.clone();
            let clear = n
                .lua
                .create_function(move |_, ()| m.call_function::<()>("clear", ()))?;
            n.api.call_function::<i64>(
                "nvim_create_autocmd",
                (
                    "User",
                    dict!(n, "once"=>true,"pattern"=>"MatchupOffscreenEnter","callback"=>clear),
                ),
            )?;
            n.highlight(true)?;
            check!(n.marks()?.len(), 0);
            check!(backgrounds()?, 0);
            check!(n.wo.get::<String>("statusline")?, "saved");
            n.wo.set("statusline", "")?;
            Ok(())
        },
    ),
    (
        "deferred timers are released on disable and window close",
        |n| {
            let enable = || {
                n.configure(
                    dict!(n,"enable"=>false),
                    dict!(n,"enable"=>true,"deferred"=>true,"deferred_show_delay"=>5),
                )
            };
            enable()?;
            n.buffer(&["()"], "")?;
            let before = timer_ids(n)?;
            n.m.call_function::<()>("highlight_deferred", ())?;
            wait_for_marks(n, 2)?;
            n.setup(false, false)?;
            check!(timer_ids(n)?, before);
            check!(n.marks()?.len(), 0);
            enable()?;
            n.cmd("split")?;
            n.m.call_function::<()>("highlight_deferred", ())?;
            check!(timer_ids(n)? != before);
            n.cmd("close")?;
            check!(timer_ids(n)?, before);
            Ok(())
        },
    ),
    (
        "deferred fade expires, refreshes after edits and releases timers",
        |n| {
            n.setup(false, false)?;
            n.buffer(&["()"], "")?;
            let before = timer_ids(n)?;
            n.configure(
                dict!(n,"enable"=>false),
                dict!(n,"enable"=>true,"deferred"=>true,
          "deferred_show_delay"=>0,"deferred_fade_time"=>15),
            )?;
            n.highlight(false)?;
            check!(n.marks()?.len(), 2);
            wait_for_marks(n, 0)?;
            n.replace(0, 1, &["[x]"])?;
            n.highlight(false)?;
            check!(n.marks()?.len(), 2);
            wait_for_marks(n, 0)?;
            n.setup(false, false)?;
            check!(timer_ids(n)?, before);
            Ok(())
        },
    ),
    (
        "nested lookups preserve fractional and outer highlight deadlines",
        |n| {
            let timeout = |ms: f64| {
                n.configure(
                    dict!(n,"enable"=>false),
                    dict!(n,"enable"=>true,"timeout"=>ms),
                )
            };
            n.buffer(&["() "], "")?;
            timeout(0.00001)?;
            n.highlight(true)?;
            check!(n.marks()?.len(), 0);
            timeout(0.0)?;
            n.highlight(true)?;
            check!(n.marks()?.len(), 2);
            // Leave enough time to enter the callback on instrumented builds.
            timeout(100.0)?;
            let module = n.m.clone();
            let opts = dict!(n,"lnum"=>1,"cnum"=>3);
            let called = std::rc::Rc::new(std::cell::Cell::new(false));
            let flag = called.clone();
            n.lua.globals().set(
                "MatchupNested",
                n.lua.create_function(move |_, ()| {
                    if flag.replace(true) {
                        return Ok(false);
                    }
                    module.call_function::<Option<Table>>(
                        "get_delim",
                        ("current", "both_all", opts.clone()),
                    )?;
                    std::thread::sleep(std::time::Duration::from_millis(125));
                    Ok(false)
                })?,
            )?;
            n.b.set("match_skip", "v:lua.MatchupNested()")?;
            n.highlight(true)?;
            check!(called.get());
            check!(n.marks()?.len(), 0);
            n.highlight(false)?;
            check!(n.marks()?.len(), 2);
            n.lua.globals().set("MatchupNested", mlua::Value::Nil)?;
            n.b.set("match_skip", "")?;
            n.highlight(false)?;
            check!(n.marks()?.len(), 2);
            Ok(())
        },
    ),
];
