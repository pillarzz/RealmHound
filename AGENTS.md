# Agent Instructions

## Code comments

Keep comments short and only where the code is not self-explanatory. Do not
restate what the code already says.

## Formatting

Before committing or pushing any Rust changes, run `cargo fmt --all` (and verify
with `cargo fmt --all -- --check`) from the `realmhound` directory. CI enforces
`rustfmt` and will fail the build on any formatting diff.

## Build & test resource limits

Cap `cargo` parallelism and lower process priority so builds/tests do not lag
interactive apps:

- Set `CARGO_BUILD_JOBS=4` and `RUST_TEST_THREADS=4` (or half of available cores
  if fewer).
- Run at low priority: `nice -n 19 ionice -c 3` (Linux), `nice -n 19` (macOS),
  or `BelowNormal` priority (Windows).
- Prefer targeted `cargo test -p <crate> <filter>` during iteration and run the
  full suite once at the end.

## Pull requests

When a pull request resolves one or more GitHub issues, put each issue on its
own `Closes #<number>` line in the PR description. Do not comma-separate issue
numbers (GitHub ignores everything after the first in `Closes #1, #2`), and do
not rely on the PR title or inline prose mentions alone. Use `Part of #<number>`
or `Refs #<number>` for issues that should remain open.

## Releases

When the user asks to prepare, create, publish, or ship a release:

1. Read `RELEASING.md`.
2. Read `docs/release-workflow.md`.
3. Follow every approval gate in the release workflow.
4. Never create or push a release tag without explicit user confirmation.
