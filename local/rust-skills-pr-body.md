## Summary

- Install rust-skills 1.7.0 as a project skill with its 268 rules, reference material and MIT license; point the Rust review protocol at the local installation.
- Prevent pinned context files from resolving outside home through symlinks/junctions. Read regular files through a directory capability on the blocking pool, bound file I/O and context size, preserve head/tail UTF-8 content, distinguish read errors, and stop waiting on cancellation.
- Keep the declared Rust 1.88 baseline: lock uuid to 1.26.1 and prefer MSRV-compatible dependency resolution. The main branch's uuid 1.29.3 requires Rust 1.89.

## Checklist

- [x] I included a `Signed-off-by` line (DCO) in each commit
- [x] Tests updated
- [x] Docs updated (`docs/rust-skills.md` and release checklist)
- [x] Security impact considered — see below

## Security impact

Pinned files no longer bypass the home boundary via path links or a canonicalize-then-open race. Reads are limited to 48,000 bytes (plus one truncation probe byte where needed) and the rendered context to 12,000 characters, including invalid paths and errors. cap-std/cap-primitives use patched version 3.4.6. Absolute links may be rejected even when their target is inside home; internal relative links remain supported. An already-running blocking filesystem operation can finish after the engine stops waiting.

## Test plan

- Project pre-commit gate passed: formatting, Clippy with `-D warnings`, cargo deny, and workspace tests on Windows (479 passed, 1 ignored Python runtime smoke test).
- `cargo +1.88 check --workspace --locked --offline`.
- Regression tests cover external junctions/symlinks, bounded reads/context, UTF-8 boundaries, head/tail preservation, missing versus unreadable files, and cancellation. Unix-only tests additionally cover internal links and directory-handle anchoring; these and Linux/Miri checks require CI.

The PR is based on current main and excludes the separate local A2A changes and engine refactor.
