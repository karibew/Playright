## Summary

<!-- Describe what changed and why. -->

Fixes #

## Area

Apply the matching label(s) to this PR (same as its issue):

- [ ] `area:cdp`
- [ ] `area:webkit`
- [ ] `area:runner`
- [ ] `area:sdk`
- [ ] `area:core`
- [ ] `documentation`

## Verification

- [ ] `nice -n 19 cargo clippy -j 2 --workspace --all-targets -- -D warnings`
- [ ] `nice -n 19 cargo test -j 2 --workspace -- --test-threads=1` (after merging `origin/main`)
- [ ] If `packages/test/src/` changed: rebuilt and committed `packages/test/dist/` (`node packages/test/scripts/build.mjs`) and typechecked `dist/index.d.ts`
- [ ] If `README.md` benchmark numbers changed: maintainer agreement + release-build measurement (`cargo test --release`)
- [ ] Independent review completed before leaving draft
