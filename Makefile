UNAME_S := $(shell uname -s)

ifeq ($(OS),Windows_NT)
  LIB  := target/release/matchup_rs.dll
  SO   := lua/matchup_rs.dll
else ifeq ($(UNAME_S),Darwin)
  LIB  := target/release/libmatchup_rs.dylib
  SO   := lua/matchup_rs.so
else
  LIB  := target/release/libmatchup_rs.so
  SO   := lua/matchup_rs.so
endif

DRIVER := $(subst matchup_rs,headless,$(subst release/,release/examples/,$(LIB)))
MRS_SUITE ?= test

.PHONY: all build install test smoke headless diff diff-ts bench bench-ts bench-local fmt clippy lint clean

all: install

## Compile the cdylib (lib name is `matchup_rs`, not the package name).
build:
	cargo build --release --locked

## Neovim's Lua C loader wants `lua/matchup_rs.so`, not `lib<crate>.so`.
## Install via a temp file + rename so a .so this nvim already dlopen'd is never
## clobbered in place (rename swaps the dirent and leaves the running inode
## mapped until restart).
##
## An explicit debug install can also be newer than a cached release.
## Compare the contents before trusting timestamps. Separate simultaneous
## installers must never write to the same temporary file.
install: build
	@mkdir -p lua
	@if [ ! -f "$(SO)" ] || [ "$(LIB)" -nt "$(SO)" ] || ! cmp -s "$(LIB)" "$(SO)"; then \
		tmp="$(SO).tmp.$$$$"; \
		trap 'rm -f "$$tmp"' EXIT; \
		cp "$(LIB)" "$$tmp" && mv "$$tmp" "$(SO)"; \
	fi

## Engine unit tests (regex translator, capture-group scanner, match_words
## parser, skip expressions, textobj/ftplugin logic).
test:
	cargo test --release --locked

## Headless smoke checks: highlight / motion / offscreen paths that tests/diff
## skips (diff runs with matchparen disabled). Once per engine.
smoke:
	tests/smoke/run.sh

## Run the Rust integration driver in Neovim, after VimEnter.
headless: install
	cargo build --release --locked --example headless
	MRS_DRIVER="$(abspath $(DRIVER))" MRS_SUITE="$(MRS_SUITE)" \
		nvim --headless -u NONE -i NONE -n \
		-c 'lua vim.schedule(assert(package.loadlib(vim.env.MRS_DRIVER, "luaopen_headless")))'

## Differential harness: both engines over every cursor position of the sample
## files, comparing JSON dumps. Needs ORIG (vim-matchup checkout) and SITE.
diff: install
	tests/diff/run.sh

diff-ts: install
	TS=1 tests/diff/run.sh

## Benchmark harnesses. Fixtures come from `python3 bench/gen.py` (gitignored).
bench: install
	bench/run.sh

bench-ts: install
	bench/ts_run.sh

## Warm lookups, cursor movement, edits and highlight rendering. No fixtures.
bench-local: MRS_SUITE = bench
bench-local: headless

fmt:
	cargo fmt --all

clippy:
	cargo clippy --locked --all-targets

lint: fmt clippy

clean:
	cargo clean
	rm -f lua/matchup_rs.so lua/matchup_rs.dll lua/matchup_rs.dylib
