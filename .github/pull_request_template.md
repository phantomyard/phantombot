## What and why

<!-- What does this change, and what problem does it fix? Link the issue: "Closes #123". -->

## How it was tested

<!-- Commands you ran, new tests, and manual checks. -->

## Checklist

- [ ] `cargo fmt --all -- --check`, `cargo clippy -p phantomyard-engine --all-targets -- -D warnings` and `cargo test -p phantomyard-engine --lib` pass (in `app/`)
- [ ] Tests added or updated (a bug fix includes a test that fails without it)
- [ ] `README.md` and docs updated if a user-visible behavior changed
- [ ] Tests don't touch the real home directory or a live install
