# Rust review skills

The repository includes rust-skills 1.7.0 from
[leonardomso/rust-skills](https://github.com/leonardomso/rust-skills), installed
under `.agents/skills/rust-skills`. The skill index, 268 rules, reference files,
upstream README and MIT license are included; upstream contributor instructions
and CI workflows are omitted. Codex discovers this project skill automatically.
Project edition 2021, MSRV 1.88 and lint policy take precedence over examples that
require a newer compiler.

The lockfile retains uuid 1.26.1 for MSRV 1.88 (uuid 1.29.3 requires 1.89).
The Cargo resolver is configured to prefer dependencies compatible with the
declared rust-version when resolving future updates.

## Pinned context fixes

The review found that pinned context files were read through unchecked symbolic
links and loaded completely with synchronous I/O before applying the character
limit. The loader now opens files relative to a `cap_std::fs::Dir` capability,
preventing resolution outside home without a canonicalize-then-open race.
`cap-std` and `cap-primitives` are locked to the patched 3.4.6 release.

Blocking filesystem work runs on the blocking pool. The engine can stop waiting
on cancellation or its deadline; an already running filesystem operation can
finish in the background. Only regular files are read, and Unix opens use
`O_NONBLOCK` so substituting a FIFO cannot block opening indefinitely.

File reads are limited to 48,000 bytes, plus a one-byte truncation probe for
small or concurrently growing files. Large files use bounded head and tail
windows. UTF-8 boundaries are handled without replacement characters, and the
rendered pinned context remains limited to 12,000 characters, including path
headers and error messages. Missing files are distinguished from other errors.

Absolute symbolic links may be rejected even when they point inside home;
use regular paths or internal relative links instead. Selecting pinned files
continues to be an operator-controlled configuration choice.

Regression coverage includes external directory links (Windows junctions),
external Unix file links, valid internal Unix links, directory-handle anchoring,
bounded reads/context, UTF-8, head/tail preservation, and cancellation.
