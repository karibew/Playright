.PHONY: build build-sdk install test clippy uninstall

build: build-sdk
	cargo build --release

build-sdk:
	node packages/test/scripts/build.mjs

install: build
	./install.sh --from-source --skip-build

test:
	cargo test --workspace -- --test-threads=1

clippy:
	cargo clippy --workspace --all-targets -- -D warnings

uninstall:
	rm -f "$(HOME)/.local/bin/playright" "$(HOME)/.local/bin/playright-webkit"
	rm -rf "$(HOME)/.playright/sdk/test" "$(HOME)/.agents/skills/playright"
