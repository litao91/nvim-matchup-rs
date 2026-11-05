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

.PHONY: all build install test smoke diff diff-ts bench bench-ts fmt clippy lint clean

all: install

## Compile the cdylib (lib name is `matchup_rs`, not the package name).
build:
	cargo build --release

## Neovim's Lua C loader wants `lua/matchup_rs.so`, not `lib<crate>.so`.
## Install via a temp file + rename so a .so this nvim already dlopen'd is never
## clobbered in place (rename swaps the dirent and leaves the running inode
## mapped until restart).
##
## Only copy when cargo actually relinked: an up-to-date build leaves $(LIB)
## older than the $(SO) installed from it, so `make install` is then a true
## no-op and build.lua's is_outdated() agrees with what's on disk.
install: build
	@mkdir -p lua
	@if [ ! -f $(SO) ] || [ $(LIB) -nt $(SO) ]; then \
		cp $(LIB) $(SO).tmp; \
		mv $(SO).tmp $(SO); \
	fi

## Engine unit tests (regex translator, capture-group scanner, match_words
## parser, skip expressions, textobj/ftplugin logic).
test:
	cargo test --release

## Headless smoke checks: highlight / motion / offscreen paths that tests/diff
## skips (diff runs with matchparen disabled). Once per engine.
smoke: install
	tests/smoke/run.sh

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

fmt:
	cargo fmt --all

clippy:
	cargo clippy --all-targets

lint: fmt clippy

clean:
	cargo clean
	rm -f lua/matchup_rs.so lua/matchup_rs.dll lua/matchup_rs.dylib
