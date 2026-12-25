# Local musl + UPX release build.
# `make` is a local build without WASM (not published). The published Linux
# package is `make wasm`, mirroring linux-x86_64-musl-wasm in release.yml.
# Produces dist/nanopi-v<version>-linux-x86_64-musl.

VERSION  := $(shell cat VERSION 2>/dev/null || grep '^version' Cargo.toml | head -1 | cut -d'"' -f2)
TARGET   := x86_64-unknown-linux-musl
NAME     := nanopi-v$(VERSION)-linux-x86_64-musl
BIN_SRC  := target/$(TARGET)/release/nanopi
BIN_OUT  := dist/$(NAME)

# Empty when already root (containers, CI). Prefixing apt-get with a
# literal `sudo` breaks every root environment with "sudo: not found".
SUDO := $(shell [ "$$(id -u)" = 0 ] || command -v sudo 2>/dev/null)

# WASM extension support is a build-time opt-in: the shipped release
# binary carries no runtime, so `[[extensions]]` entries are ignored
# with a warning. These targets are the other build.
WASM_NAME    := $(NAME)-wasm
WASM_BIN_OUT := dist/$(WASM_NAME)
WASM_DBG_BIN := target/debug/nanopi
PLUGIN_SRC   := examples/wasm-plugin
PLUGIN_WASM  := $(PLUGIN_SRC)/target/wasm32-wasip1/release/nanopi_example_plugin.wasm
PLUGIN_OUT   := dist/nanopi-example-plugin.component.wasm

# Same three-step recipe as `plugin` below, targeting `extension-events`
# instead of `extension-commands` — this plugin also subscribes to
# lifecycle events.
EVENTS_SRC   := examples/wasm-plugin-events
EVENTS_WASM  := $(EVENTS_SRC)/target/wasm32-wasip1/release/nanopi_events_plugin.wasm
EVENTS_OUT   := dist/nanopi-events-plugin.component.wasm

# The memory plugin: tools plus one slash command, no events, so it
# targets `extension-commands` like `plugin` does.
MEMORY_SRC   := examples/wasm-plugin-memory
MEMORY_WASM  := $(MEMORY_SRC)/target/wasm32-wasip1/release/nanopi_memory_plugin.wasm
MEMORY_OUT   := dist/nanopi-memory-plugin.component.wasm

# The report plugin: tools, a command AND one event subscription, so it
# sits at the top of the ladder on `extension-events`.
REPORT_SRC   := examples/wasm-plugin-report
REPORT_WASM  := $(REPORT_SRC)/target/wasm32-wasip1/release/nanopi_report_plugin.wasm
REPORT_OUT   := dist/nanopi-report-plugin.component.wasm

.PHONY: all check clean ensure-target ensure-tools build pack \
        wasm wasm-debug build-wasm plugin plugin-events plugin-memory \
        plugin-report test-wasm ensure-wasm-tools ensure-musl-cc

all: pack

check: ensure-target ensure-tools
	@echo "all prerequisites present"

ensure-target:
	@command -v rustup >/dev/null 2>&1 || { \
		echo "rustup not found on PATH; install rustup (https://rustup.rs) or add ~/.cargo/bin to PATH"; \
		exit 1; \
	}
	@if ! rustup target list --installed | grep -q $(TARGET); then \
		echo "installing rustup target $(TARGET)"; \
		rustup target add $(TARGET); \
	fi

# Only upx here; the musl C compiler is checked by `ensure-musl-cc`.
#
# Never fatal: `pack` still produces a working, merely-unpacked binary
# without upx. It says so loudly instead.
ensure-tools:
	@if command -v upx >/dev/null 2>&1; then \
		echo "upx present"; \
	elif command -v apt-get >/dev/null 2>&1 && . /etc/os-release 2>/dev/null && \
	     case "$$ID$$ID_LIKE" in *debian*|*ubuntu*) true;; *) false;; esac; then \
		echo "installing upx-ucl (apt)"; \
		$(SUDO) apt-get update && $(SUDO) apt-get install -y --no-install-recommends upx-ucl || \
			echo "WARNING: upx install failed — continuing unpacked"; \
	else \
		echo "WARNING: upx not found and cannot auto-install on this system."; \
		echo "         Install it manually for a packed binary; the build still works."; \
	fi

# ensure-musl-cc first: a missing compiler must fail before
# ensure-target's `rustup target add` downloads anything.
build: ensure-musl-cc ensure-target
	cargo build --release --target $(TARGET)

# ensure-tools belongs here, not only on `check`: packing is what needs
# upx, and for a long time nothing in the default `make` path ran
# ensure-tools at all, so upx was never installed and the `|| true`
# below swallowed its absence. `make` exited 0 having shipped a 4.4 MB
# binary where a 1.6 MB one was intended.
pack: build ensure-tools
	@mkdir -p dist
	cp $(BIN_SRC) $(BIN_OUT)
	strip $(BIN_OUT) || true
	@# UPX-pack: --best --lzma shrinks ~2.7x at ~100 ms startup cost,
	@# which is unnoticeable for TUI use. A upx failure must not fail the
	@# whole build (the unpacked binary is still usable) but it must not
	@# pass unnoticed either — that is the bug this warning exists for.
	@if command -v upx >/dev/null 2>&1; then \
		upx --best --lzma $(BIN_OUT) || \
			echo "WARNING: upx failed; $(BIN_OUT) is left UNPACKED"; \
	else \
		echo "WARNING: upx unavailable; $(BIN_OUT) is UNPACKED (~2.7x larger)"; \
	fi
	@ls -lh $(BIN_OUT)

# ─── WASM extensions ────────────────────────────────────────────────

# A host binary that can load plugins: same musl + UPX pipeline as
# `pack` above, just with the runtime compiled in. Output lands beside
# the stock artifact as dist/nanopi-v<version>-linux-x86_64-musl-wasm.
#
# RELEASE, and not for size reasons. wasmtime embeds cranelift, a JIT
# compiler, and an unoptimized build is ~10x slower at the one thing it
# does here — measured startup-through-plugin-load on the example
# plugin: 962 ms debug vs 138 ms release. That cost is paid again on
# every `/new`, `/resume`, and `/fork`, which is slow enough to read as
# a bug in the plugin system rather than as a debug build. Use
# `make wasm-debug` when you actually need a backtrace.
#
# What the runtime actually costs, measured on this project:
#
#                          size      startup+plugin load
#   musl, no wasm          4.1 MB    —
#   musl + wasm            7.2 MB    138 ms
#   musl + wasm + UPX      2.5 MB    329 ms
#
# So UPX is a bigger win here than on the stock binary (66% off) and a
# bigger cost too: ~190 ms, not the ~100 ms quoted above `pack`. That
# is decompression, paid once per process launch — unlike the cranelift
# cost, it is NOT paid again on `/new`.
#
# NOTE: this and `build` write the same path,
# target/$(TARGET)/release/nanopi, with different feature sets. Running
# `make` after `make wasm` (or the reverse) therefore triggers a full
# rebuild rather than reusing the artifact. Both copy into dist/ under
# distinct names, so the outputs never clobber each other.
wasm: build-wasm ensure-tools
	@mkdir -p dist
	cp $(BIN_SRC) $(WASM_BIN_OUT)
	strip $(WASM_BIN_OUT) || true
	@if command -v upx >/dev/null 2>&1; then \
		upx --best --lzma $(WASM_BIN_OUT) || \
			echo "WARNING: upx failed; $(WASM_BIN_OUT) is left UNPACKED"; \
	else \
		echo "WARNING: upx unavailable; $(WASM_BIN_OUT) is UNPACKED (~3x larger)"; \
	fi
	@ls -lh $(WASM_BIN_OUT)
	@echo "point it at a plugin with an [[extensions]] entry in config.toml"

build-wasm: ensure-musl-cc ensure-target
	cargo build --release --target $(TARGET) --features wasm

# A musl C compiler is required for the musl target, stock build and
# wasm build alike. Rust's musl rust-std is self-contained for Rust code,
# but the C dependencies (ring, and wasmtime's build step with --features
# wasm) are compiled by cc-rs, which looks for `x86_64-linux-musl-gcc`
# and then `musl-gcc` for this target. The repo's `.cargo/config.toml`
# does NOT configure a linker (it only sets `[test] jobs = 1`); CI
# installs `musl-tools` and sets none either, and the optional
# `linker = "musl-gcc"` in the README is a user-level ~/.cargo/config.toml
# snippet. Without a compiler the build dies deep in cargo at something
# like
#   error occurred in cc-rs: failed to find tool "x86_64-linux-musl-gcc"
# which names a tool, not a cause. Fail early with the fix instead.
#
# Check only, never installs: CI installs `musl-tools` in its own step
# (release.yml, "install musl toolchain"), and a local build should not
# silently run apt. Override MUSL_CCS to test the failure path, e.g.
#   make build MUSL_CCS=/nonexistent
MUSL_CCS := x86_64-linux-musl-gcc musl-gcc

ensure-musl-cc:
	@for cc in $(MUSL_CCS); do \
		if command -v $$cc >/dev/null 2>&1; then \
			echo "musl C compiler present ($$cc)"; \
			exit 0; \
		fi; \
	done; \
	echo "ERROR: no musl C compiler found (looked for: $(MUSL_CCS))."; \
	echo "       Building $(TARGET) needs one for the C dependencies."; \
	echo "       Debian/Ubuntu: sudo apt install -y musl-tools build-essential"; \
	echo "       (CI does: sudo apt-get update && sudo apt-get install -y musl-tools)"; \
	exit 1

# Same binary, unoptimized, on the native target — musl is pointless
# for a debug build you are not shipping. ~10x slower to load a plugin
# and ~30x larger (233 MB, mostly debuginfo); take it only when you
# need a backtrace or a debugger.
wasm-debug:
	cargo build --features wasm
	@ls -lh $(WASM_DBG_BIN) | awk '{print "built " $$9 " (" $$5 ") — unoptimized, expect slow plugin loads"}'

# The example plugin, as a loadable component. Three steps, and the
# middle one is the one everybody forgets: `cargo build` alone emits a
# core MODULE, which the host rejects — `component embed` bakes in the
# WIT world and `component new` wraps it as a component.
#
# --world extension-commands, NOT extension: this example registers
# slash commands. `wit/` declares two worlds, so --world is no longer
# optional. A tool-only plugin should target `extension`.
plugin: ensure-wasm-tools
	cargo build --manifest-path $(PLUGIN_SRC)/Cargo.toml \
		--target wasm32-wasip1 --release
	@mkdir -p dist
	wasm-tools component embed wit/ $(PLUGIN_WASM) \
		-o dist/embedded.wasm --world extension-commands
	wasm-tools component new dist/embedded.wasm -o $(PLUGIN_OUT)
	@rm -f dist/embedded.wasm
	@echo
	@echo "built $(PLUGIN_OUT) — exports:"
	@wasm-tools component wit $(PLUGIN_OUT) | grep -E '^\s+export' || true

plugin-events: ensure-wasm-tools
	cargo build --manifest-path $(EVENTS_SRC)/Cargo.toml \
		--target wasm32-wasip1 --release
	@mkdir -p dist
	wasm-tools component embed wit/ $(EVENTS_WASM) \
		-o dist/embedded-events.wasm --world extension-events
	wasm-tools component new dist/embedded-events.wasm -o $(EVENTS_OUT)
	@rm -f dist/embedded-events.wasm
	@echo
	@echo "built $(EVENTS_OUT) — exports:"
	@wasm-tools component wit $(EVENTS_OUT) | grep -E '^\s+export' || true

plugin-memory: ensure-wasm-tools
	cargo build --manifest-path $(MEMORY_SRC)/Cargo.toml \
		--target wasm32-wasip1 --release
	@mkdir -p dist
	wasm-tools component embed wit/ $(MEMORY_WASM) \
		-o dist/embedded-memory.wasm --world extension-commands
	wasm-tools component new dist/embedded-memory.wasm -o $(MEMORY_OUT)
	@rm -f dist/embedded-memory.wasm
	@echo
	@echo "built $(MEMORY_OUT) — exports:"
	@wasm-tools component wit $(MEMORY_OUT) | grep -E '^\s+export' || true

plugin-report: ensure-wasm-tools
	cargo build --manifest-path $(REPORT_SRC)/Cargo.toml \
		--target wasm32-wasip1 --release
	@mkdir -p dist
	wasm-tools component embed wit/ $(REPORT_WASM) \
		-o dist/embedded-report.wasm --world extension-events
	wasm-tools component new dist/embedded-report.wasm -o $(REPORT_OUT)
	@rm -f dist/embedded-report.wasm
	@echo
	@echo "built $(REPORT_OUT) — exports:"
	@wasm-tools component wit $(REPORT_OUT) | grep -E '^\s+export' || true

ensure-wasm-tools:
	@command -v wasm-tools >/dev/null 2>&1 || { \
		echo "wasm-tools not found: cargo install wasm-tools --locked"; \
		exit 1; \
	}
	@# wasm32-wasip1 may be installed without rustup knowing (a manual
	@# std drop-in), so check the toolchain dir rather than trusting
	@# `rustup target list --installed`, which would report it missing
	@# and send you to install something you already have.
	@ls -d $$(rustc --print sysroot)/lib/rustlib/wasm32-wasip1 >/dev/null 2>&1 || { \
		echo "wasm32-wasip1 std not found: rustup target add wasm32-wasip1"; \
		exit 1; \
	}

# Kept serial for now: the parallel evidence below covers the default
# feature set only, and the wasm suite has not been measured in parallel.
# The original reason (a panicking test poisoning the NANOPI_HOME lock)
# no longer holds: TEST_LOCK is only taken via test_lock(), which
# recovers from poison (src/lib.rs). The default suite runs in parallel:
# 5 consecutive `cargo test --all-targets` runs under CPU load, 0 failures
# (143-213 s under load; earlier serial runs: 562-877 s).
# Use --test-threads=1 only to
# re-check when you suspect tests are interfering with each other.
test-wasm:
	cargo test --features wasm -- --test-threads=1

# Usage: make bump VERSION=x.y.z
# Updates the VERSION file and the Cargo.toml `version` line.
bump:
ifndef VERSION
	@echo "Usage: make bump VERSION=x.y.z"
	@exit 1
endif
	@echo -n "$(VERSION)" > VERSION
# Confined to the [package] section. Cargo.toml has a SECOND line
# starting with `version = ` — wasmtime's, since it is declared as a
# `[dependencies.wasmtime]` table rather than inline — and an
# unaddressed sed rewrote that one too, pinning the dependency to
# nanopi's own version number and breaking the build.
	@sed -i '/^\[package\]/,/^\[dependencies/ s/^version = ".*"/version = "$(VERSION)"/' Cargo.toml
	@grep -q '^version = "$(VERSION)"' Cargo.toml || { echo "bump: Cargo.toml [package] version not updated"; exit 1; }
	@grep -q '^version = "19"' Cargo.toml || { echo "bump: clobbered the wasmtime dependency version — check Cargo.toml"; exit 1; }
	@echo "Updated VERSION and Cargo.toml to $(VERSION)."
	@echo "Next: git commit -am 'chore: bump to v$(VERSION)' && git tag v$(VERSION) && git push && git push --tags"

clean:
	cargo clean
	rm -rf dist
