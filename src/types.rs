//! Core runtime types: positions, delimiters, matching lists.

use std::collections::{BTreeMap, HashMap};

use crate::words::{Grp, Side, WordId};

/// Sentinel word id for delims in a matching list that are mids
/// (vim uses the string '__mid__').
pub const MID_SENTINEL: WordId = usize::MAX;

/// 1-based line number, 1-based byte column (vim conventions).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Pos {
    pub lnum: usize,
    pub cnum: usize,
}

impl Pos {
    pub fn new(lnum: usize, cnum: usize) -> Pos {
        Pos { lnum, cnum }
    }

    pub fn smaller(&self, other: &Pos) -> bool {
        self < other
    }

    pub fn larger(&self, other: &Pos) -> bool {
        self > other
    }
}

/// Port of matchup#pos#next (pos.vim:64): next character position,
/// wrapping to the next line past end-of-line.
pub fn pos_next(line: &str, p: Pos) -> Pos {
    let i = p.cnum.saturating_sub(1);
    if i < line.len() {
        let mut j = i;
        while j > 0 && !line.is_char_boundary(j) {
            j -= 1;
        }
        if let Some(c) = line[j..].chars().next() {
            let charlen = c.len_utf8();
            if j + charlen < line.len() {
                return Pos::new(p.lnum, j + charlen + 1);
            }
        }
    }
    Pos::new(p.lnum + 1, 1)
}

/// Port of matchup#pos#prev (pos.vim:88): previous character position.
/// `line` is the text of `p.lnum`, `prev_line` the text of `p.lnum - 1`.
pub fn pos_prev(line: &str, prev_line: &str, p: Pos) -> Pos {
    if p.cnum > 1 {
        let prefix_end = (p.cnum - 1).min(line.len());
        let mut k = prefix_end;
        while k > 0 && !line.is_char_boundary(k) {
            k -= 1;
        }
        if k > 0 {
            if let Some(c) = line[..k].chars().next_back() {
                k -= c.len_utf8();
            }
        }
        Pos::new(p.lnum, k + 1)
    } else {
        let last = prev_line
            .char_indices()
            .next_back()
            .map_or(1, |(i, _)| i + 1);
        Pos::new(p.lnum.saturating_sub(1).max(1), last)
    }
}

/// A located delimiter (port of vim-matchup's delim dict).
#[derive(Clone, Debug)]
pub struct Delim {
    pub lnum: usize,
    pub cnum: usize,
    /// The matched text (match extent).
    pub match_: String,
    pub side: Side,
    /// Index into the delimiter sets.
    pub set: usize,
    /// Word id within the set: 0 = open, 1..n = mids, n+1 = close,
    /// MID_SENTINEL for matching-list entries.
    pub word_id: WordId,
    /// Skip state at the match.
    pub skip: bool,
    /// Captured groups indexed by open-pattern backref number.
    pub groups: HashMap<Grp, String>,
    /// Partially resolved open pattern for upward searches ('' = none).
    pub augment_str: String,
    pub augment_unresolved: BTreeMap<Grp, Grp>,
    pub highlighting: bool,
    pub match_index: usize,
    /// Tree-sitter scope metadata, shared by entries in a matching list.
    pub ts: Option<std::rc::Rc<crate::treesitter::CachedDelim>>,
}

impl Delim {
    pub fn pos(&self) -> Pos {
        Pos::new(self.lnum, self.cnum)
    }

    /// Port of matchup#delim#end_offset (delim.vim:313): byte index of
    /// the last character of the match.
    pub fn end_offset(&self) -> usize {
        match self.match_.chars().next_back() {
            Some(c) => self.match_.len() - c.len_utf8(),
            None => 0,
        }
    }

    pub fn end_pos(&self) -> Pos {
        Pos::new(self.lnum, self.cnum + self.end_offset())
    }
}

/// The list of delimiters forming one complete match group
/// (open, mids..., close) with circular links, port of the
/// matching_list built by matchup#delim#get_matching (delim.vim:101-146).
#[derive(Clone, Debug, Default)]
pub struct MatchingList {
    pub delims: Vec<Delim>,
    pub seed: usize,
    /// A virtual, zero-width close marks the scope end but is skipped by
    /// circular motions. All nonempty entries are contiguous in source order.
    pub cycle_len: usize,
}

impl MatchingList {
    pub fn len(&self) -> usize {
        self.delims.len()
    }

    pub fn is_empty(&self) -> bool {
        self.delims.is_empty()
    }

    pub fn open(&self) -> &Delim {
        &self.delims[0]
    }

    pub fn close(&self) -> &Delim {
        self.delims.last().unwrap()
    }

    pub fn seed_index(&self) -> usize {
        self.seed
    }

    pub fn next_of(&self, i: usize) -> usize {
        if i + 1 < self.cycle_len {
            i + 1
        } else {
            0
        }
    }

    pub fn prev_of(&self, i: usize) -> usize {
        if i > 0 {
            i - 1
        } else {
            self.cycle_len.saturating_sub(1)
        }
    }

    /// Take one step explicitly to handle a seed at a virtual close. From
    /// there the motion is periodic, even for a very large user count.
    pub fn advance(&self, i: usize, down: bool, count: usize) -> usize {
        if count == 0 || self.cycle_len == 0 {
            return i;
        }
        let n = self.cycle_len;
        let remaining = (count - 1) % n;
        if down {
            (self.next_of(i) + remaining) % n
        } else {
            (self.prev_of(i) + n - remaining) % n
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counted_motion_wraps_and_skips_virtual_end() {
        for n in 1..=8 {
            let list = MatchingList {
                cycle_len: n,
                ..Default::default()
            };
            for start in 0..=n {
                for down in [false, true] {
                    let mut i = start;
                    for count in 0..=4 * n {
                        assert_eq!(list.advance(start, down, count), i);
                        i = if down {
                            if i + 1 >= n {
                                0
                            } else {
                                i + 1
                            }
                        } else if i == 0 {
                            n - 1
                        } else {
                            i - 1
                        };
                    }
                    let count = usize::MAX;
                    assert_eq!(
                        list.advance(start, down, count),
                        list.advance(start, down, 1 + (count - 1) % n)
                    );
                }
            }
        }
    }

    #[test]
    fn position_ordering() {
        assert!(Pos::new(10, 5).smaller(&Pos::new(11, 1)));
        assert!(Pos::new(10, 5).larger(&Pos::new(10, 4)));
        assert!(Pos::new(1, 100_000) < Pos::new(1, 100_001));
        assert!(Pos::new(1, 200_000) < Pos::new(2, 1));
    }

    #[test]
    fn next_prev_ascii() {
        assert_eq!(pos_next("abcdef", Pos::new(3, 2)), Pos::new(3, 3));
        // past EOL wraps
        assert_eq!(pos_next("ab", Pos::new(3, 2)), Pos::new(4, 1));
        assert_eq!(pos_prev("abcdef", "", Pos::new(3, 3)), Pos::new(3, 2));
        // prev at col 1 goes to previous line's strlen
        assert_eq!(pos_prev("x", "abcdef", Pos::new(3, 1)), Pos::new(2, 6));
        assert_eq!(pos_prev("x", "", Pos::new(1, 1)), Pos::new(1, 1));
    }

    #[test]
    fn next_prev_multibyte() {
        // "é" is 2 bytes
        assert_eq!(pos_next("éx", Pos::new(1, 1)), Pos::new(1, 3));
        assert_eq!(pos_prev("éx", "", Pos::new(1, 3)), Pos::new(1, 1));
        assert_eq!(pos_prev("x", "a一", Pos::new(2, 1)), Pos::new(1, 2));
    }

    #[test]
    fn end_offset_works() {
        let d = Delim {
            lnum: 1,
            cnum: 1,
            match_: "abc".to_string(),
            side: Side::Open,
            set: 0,
            word_id: 0,
            skip: false,
            groups: HashMap::new(),
            augment_str: String::new(),
            augment_unresolved: BTreeMap::new(),
            highlighting: false,
            match_index: 0,
            ts: None,
        };
        assert_eq!(d.end_offset(), 2);
        assert_eq!(d.end_pos(), Pos::new(1, 3));
        let mut e = d.clone();
        e.match_ = "é".to_string();
        assert_eq!(e.end_offset(), 0); // single char, byte index 0
        e.match_ = "".to_string();
        assert_eq!(e.end_offset(), 0);
    }
}
