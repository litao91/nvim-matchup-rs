//! A snapshot is shared by all operations on one buffer revision. Classic
//! searches pull only the blocks they touch. A Tree-sitter parse needs the
//! whole source, which then also serves all classic lookups on that revision.

use std::cell::{Cell, OnceCell};
use std::ops::Range;
use std::rc::Rc;

use nvim_oxi::api::Buffer;

use crate::state::State;

pub(crate) const BLOCK_LINES: usize = 128;

/// Newline-terminated source with a sentinel offset after the last line.
pub(crate) struct Source {
    pub text: String,
    pub line_starts: Vec<usize>,
}

impl Source {
    fn fetch(buf: &Buffer, start: usize, end: usize) -> Option<Self> {
        let mut text = String::new();
        let mut line_starts = Vec::with_capacity(end - start + 1);
        crate::nvimrs::read_lines(buf, start..end, |bytes| {
            line_starts.push(text.len());
            push_line(&mut text, bytes);
        })?;
        if line_starts.len() != end - start {
            return None;
        }
        line_starts.push(text.len());
        Some(Self { text, line_starts })
    }

    /// Reuse unchanged byte ranges and adjust offsets for the suffix. Keep
    /// the original immutable while other callbacks may still reference it.
    fn splice(&self, first: usize, end: usize, replacement: &Self) -> Self {
        let from = self.line_starts[first];
        let to = self.line_starts[end];
        let mut text =
            String::with_capacity(self.text.len() - (to - from) + replacement.text.len());
        text.push_str(&self.text[..from]);
        text.push_str(&replacement.text);
        text.push_str(&self.text[to..]);

        let inserted = replacement.line_starts.len() - 1;
        let mut line_starts = Vec::with_capacity(self.line_starts.len() - (end - first) + inserted);
        line_starts.extend_from_slice(&self.line_starts[..first]);
        line_starts.extend(replacement.line_starts[..inserted].iter().map(|i| from + i));
        let after = from + replacement.text.len();
        line_starts.extend(self.line_starts[end..].iter().map(|i| after + (i - to)));
        Self { text, line_starts }
    }

    fn get(&self, row: usize) -> Option<&str> {
        let end = *self.line_starts.get(row + 1)?;
        self.text.get(self.line_starts[row]..end - 1)
    }
}

// Invalid UTF-8 is legal in a Neovim buffer. U+FFFD would shift all subsequent
// byte columns, so keep one placeholder per invalid byte instead.
fn push_line(text: &mut String, bytes: &[u8]) {
    for chunk in bytes.utf8_chunks() {
        text.push_str(chunk.valid());
        text.extend(std::iter::repeat_n(' ', chunk.invalid().len()));
    }
    text.push('\n');
}

/// A single observed line replacement, in the zero-based half-open
/// coordinates supplied by nvim_buf_attach. Never replay a partial history.
#[derive(Clone, Copy, Debug)]
struct Change {
    tick: u32,
    first: usize,
    old_end: usize,
    new_end: usize,
    old_bytes: usize,
}

/// Callbacks only record coordinates. Reading Neovim, copying the source and
/// parsing remain lazy. A weak reference lets the callback detach after the
/// buffer is unloaded without retaining the buffer or the plugin.
#[derive(Default)]
pub(crate) struct Changes {
    observed: Cell<Option<u32>>,
    pending: Cell<Option<Change>>,
}

impl Changes {
    fn record(&self, event: Option<Change>) {
        // Multiple events with the same tick cannot be replayed from the
        // latest one alone, even if a lookup already consumed the first.
        let tick = event.map(|change| change.tick);
        let unique = self.observed.replace(tick) != tick;
        self.pending.set(event.filter(|_| unique));
    }

    pub fn attach(state: &State, buf: i32) -> Option<Rc<Self>> {
        use mlua::{ObjectLike, Value};
        type LinesEvent = (Value, i32, Option<u32>, usize, usize, usize, usize);
        let rt = state.runtime.get()?;
        let lua = rt.lua.try_upgrade()?;
        let changes = Rc::new(Self::default());
        let weak = Rc::downgrade(&changes);
        let on_lines = lua
            .create_function(
                move |_, (_, _, tick, first, old_end, new_end, old_bytes): LinesEvent| {
                    let Some(changes) = weak.upgrade() else {
                        return Ok(true);
                    };
                    changes.record(tick.map(|tick| Change {
                        tick,
                        first,
                        old_end,
                        new_end,
                        old_bytes,
                    }));
                    Ok(false)
                },
            )
            .ok()?;
        let opts = lua.create_table().ok()?;
        opts.set("on_lines", on_lines).ok()?;
        let attached = rt
            .api
            .call_function::<bool>("nvim_buf_attach", (buf, false, opts))
            .ok()?;
        attached.then_some(changes)
    }

    /// Return the new source and the replaced byte range in the old one.
    /// Everything outside this range was copied directly from that source.
    pub fn update(
        &self,
        lines: &Lines,
        tick: u32,
        source: &Rc<Source>,
    ) -> Option<(Rc<Source>, Range<usize>)> {
        let change = self.pending.take()?;
        if tick.checked_add(1)? != lines.tick
            || change.tick != lines.tick
            || change.first > change.old_end
            || change.first > change.new_end
            || change.new_end > lines.total
            || source
                .line_starts
                .len()
                .checked_sub(1)?
                .checked_sub(change.old_end)?
                != lines.total - change.new_end
        {
            return None;
        }
        let old = source.line_starts[change.first]..source.line_starts[change.old_end];
        if old.len() != change.old_bytes {
            return None;
        }
        let replacement = lines.fetch(change.first, change.new_end)?;
        if source.text[old.clone()] == replacement.text {
            return Some((Rc::clone(source), old));
        }
        let new = source.splice(change.first, change.old_end, &replacement);
        Some((Rc::new(new), old))
    }
}

pub struct Lines {
    buf: Buffer,
    pub tick: u32,
    pub total: usize,
    full: OnceCell<Rc<Source>>,
    blocks: OnceCell<Vec<OnceCell<Source>>>,
}

impl Lines {
    pub fn snapshot(state: &State, buf: &Buffer) -> Option<Rc<Self>> {
        let tick = buf.get_changedtick().ok()?;
        if let Some(prev) = state.snapshot.borrow().as_ref() {
            if prev.buf.handle() == buf.handle() && prev.tick == tick {
                return Some(Rc::clone(prev));
            }
        }
        let lines = Rc::new(Self {
            buf: buf.clone(),
            tick,
            total: buf.line_count().ok()?,
            full: OnceCell::new(),
            blocks: OnceCell::new(),
        });
        *state.snapshot.borrow_mut() = Some(Rc::clone(&lines));
        Some(lines)
    }

    pub fn bufnr(&self) -> i32 {
        self.buf.handle()
    }

    fn fetch(&self, start: usize, end: usize) -> Option<Source> {
        // A skip expression may have re-entered Neovim and edited the buffer.
        // Never mix revisions or cache an unsuccessful read.
        if self.buf.get_changedtick().ok()? != self.tick {
            return None;
        }
        Source::fetch(&self.buf, start, end)
    }

    pub(crate) fn source(&self) -> Option<Rc<Source>> {
        if let Some(source) = self.full.get() {
            return Some(Rc::clone(source));
        }
        // The caller can reuse the old source if a new changedtick did
        // not actually change any bytes.
        Some(Rc::new(self.fetch(0, self.total)?))
    }

    pub(crate) fn share_source(&self, source: &Rc<Source>) {
        let _ = self.full.set(Rc::clone(source));
    }

    pub fn get1(&self, lnum: usize) -> Option<&str> {
        let row = lnum.checked_sub(1)?;
        if row >= self.total {
            return None;
        }
        if let Some(source) = self.full.get() {
            return source.get(row);
        }
        let blocks = self.blocks.get_or_init(|| {
            (0..self.total.div_ceil(BLOCK_LINES))
                .map(|_| OnceCell::new())
                .collect()
        });
        let index = row / BLOCK_LINES;
        let block = &blocks[index];
        if block.get().is_none() {
            let start = index * BLOCK_LINES;
            let data = self.fetch(start, (start + BLOCK_LINES).min(self.total))?;
            let _ = block.set(data);
        }
        block.get()?.get(row % BLOCK_LINES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(lines: &[&str]) -> Source {
        let mut text = String::new();
        let mut line_starts = vec![0];
        for line in lines {
            push_line(&mut text, line.as_bytes());
            line_starts.push(text.len());
        }
        Source { text, line_starts }
    }

    #[test]
    fn splice_preserves_text_line_offsets_and_sentinel() {
        let lines = ["a", "", "界", "b", "c", "😊", ""];
        let original = source(&lines);
        for first in 0..=lines.len() {
            for end in first..=lines.len() {
                for new in [&[][..], &[""], &["ü", "x", ""], &["😊 ab"]] {
                    let mut expected = lines.to_vec();
                    expected.splice(first..end, new.iter().copied());
                    let expected = source(&expected);
                    let result = original.splice(first, end, &source(new));
                    assert_eq!(result.text, expected.text);
                    assert_eq!(result.line_starts, expected.line_starts);
                }
            }
        }
    }

    #[test]
    fn ambiguous_and_preview_edits_cannot_be_replayed() {
        let changes = Changes::default();
        let edit = |tick| {
            Some(Change {
                tick,
                first: 0,
                old_end: 1,
                new_end: 1,
                old_bytes: 1,
            })
        };
        changes.record(edit(10));
        assert!(changes.pending.take().is_some());
        for _ in 0..3 {
            changes.record(edit(10));
            assert!(changes.pending.get().is_none());
        }
        changes.record(edit(11));
        assert!(changes.pending.get().is_some());
        changes.record(None);
        assert!(changes.pending.get().is_none());
    }

    #[test]
    fn invalid_bytes_preserve_columns() {
        let mut text = String::new();
        push_line(&mut text, b"x\xff\xe2\x94()");
        push_line(&mut text, "一\0()".as_bytes());
        assert_eq!(text, "x   ()\n一\0()\n");
        let source = Source {
            text,
            line_starts: vec![0, 7, 14],
        };
        for row in 0..2 {
            assert_eq!(source.get(row).unwrap().find('('), Some(4));
        }
        assert_eq!(source.get(2), None);
    }
}
