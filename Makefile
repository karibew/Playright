.PHONY: build build-sdk install test test-fast test-sdk test-rust clippy bench-snapshot bench-release test-realistic uninstall

PLAYRIGHT_BIN ?= $(CURDIR)/target/release/playright

build: build-sdk
	cargo build --release

build-sdk:
	node packages/test/scripts/build.mjs

install: build
	./install.sh --from-source --skip-build

test-sdk: build-sdk
	node --test packages/test/tests/*.test.ts packages/test/tests/sdk_audit_regressions.test.mjs

test-fast: test-sdk
	cargo test --lib --bins --workspace --exclude playright-daemon -- --test-threads=2
	cargo test --lib --bins -p playright-daemon -- --test-threads=1
	cargo test -p playright-cli --test cli_offline -- --test-threads=4

test-rust:
	cargo test --lib --bins --workspace --exclude playright-daemon -- --test-threads=2
	cargo test --lib --bins -p playright-daemon -- --test-threads=1
	cargo test -p playright-cli --test cli_offline -- --test-threads=4
	cargo test -p playright-daemon --test flight_recorder_e2e -- --test-threads=1
	@args=""; for f in crates/playright-cli/tests/*.rs; do \
		name=$$(basename "$$f" .rs); \
		[ "$$name" = "cli_offline" ] && continue; \
		args="$$args --test $$name"; \
	done; \
	cargo test -p playright-cli $$args -- --test-threads=1

test: test-sdk test-rust

clippy:
	cargo clippy --workspace --all-targets -- -D warnings

bench-snapshot:
	cargo test --release -p playright-cli --test phase3_acceptance test_retina_snapshot_strict_35ms_budget -- --ignored --nocapture

bench-release:
	node scripts/benchmark-release.mjs $(BENCH_ARGS)

test-realistic: build
	cd trials/realistic-suite && PLAYRIGHT_TEST_PKG_DIR="$(CURDIR)/packages/test" "$(PLAYRIGHT_BIN)" test

uninstall:
	rm -f "$(HOME)/.local/bin/playright" "$(HOME)/.local/bin/playright-webkit"
	rm -rf "$(HOME)/.playright/sdk/test" "$(HOME)/.agents/skills/playright"
