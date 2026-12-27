.PHONY: build build-sdk install test test-sdk test-rust clippy bench-snapshot bench-release test-realistic uninstall

PLAYRIGHT_BIN ?= $(CURDIR)/target/release/playright

build: build-sdk
	cargo build --release

build-sdk:
	node packages/test/scripts/build.mjs

install: build
	./install.sh --from-source --skip-build

test-sdk: build-sdk
	node --test packages/test/tests/*.test.ts packages/test/tests/sdk_audit_regressions.test.mjs

test-rust:
	cargo test --workspace -- --test-threads=1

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
