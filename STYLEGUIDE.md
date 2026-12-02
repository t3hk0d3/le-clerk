# Le Clerk styleguide

The single styleguide for this project. Every task and plan follows it.

## Formatting
- `cargo fmt` with the default config (`rustfmt.toml` is intentionally empty).
- Import convention, checked manually in review: `use` lines are grouped as std,
  then external crates, then crate-local, each group a separate block, with
  module-level granularity (`use std::io;`, not one `use` per item or a deeply
  nested tree). Stable rustfmt cannot enforce this (`group_imports` and
  `imports_granularity` are nightly-only), so reviewers check it.

## Lints
- `cargo clippy --all-targets -- -D warnings`.
- `clippy::pedantic` is warned. Allow a lint per item only, with a comment
  giving the reason.

## Naming
- Follow the Rust API Guidelines.
- Modules are singular nouns.
- Constructors are `new`, `open` or `parse`.
- Boolean fields read as statements (`interruptible`, `retiring`).

## Errors
- Library modules use `thiserror` enums, defined in the module that owns them.
- Only `main.rs` and `cli/*` use `anyhow`.
- No `unwrap()` / `expect()` outside tests, except for proven invariants, with
  a comment stating the invariant.
- API error codes are `snake_case` strings derived from the enum variant.
  The deliberate exceptions, where the code says more than the variant name
  or one code covers two variants:
  - `StoreError::Sqlite` is `database_error`, `Corrupt` is `corrupt_database`.
  - `StoreError::TooNew` and `SchemaTooNew` are both `store_too_new`: a newer
    clerk wrote the database, whichever way, and this one refuses it.
  - `AdminError::Invalid` is `invalid_argument`.
  - `IdError::Invalid` is `invalid_id`, as `Invalid` alone would say nothing
    on the wire.
  - `ScopeError::Git` is `git_failed`.
  - `SchedulerError::Borrowed` is `bad_state`: a borrower's lease is in a
    state that does not allow handing it to a process.
  - `SchedulerError::ProcessHeld` is `bad_state`: a process-held lease is
    in a state that does not allow making it interruptible.
  - `SchedulerError::NoteOnDecline` is `bad_state`: an offered lease is in
    a state that does not allow leaving a note.
  A new exception goes in this list.

## Time
- Never call `SystemTime::now()` outside `clock.rs`.

## Async
- tokio. Blocking SQLite work runs only on the engine's thread, never in async
  handlers.

## Logging
- `tracing`. The daemon logs to its log file and the CLI to stderr. Nothing goes
  to stdout except command output.

## Tests
- Unit tests for pure functions go in a `mod tests` in the same file.
- Behaviour tests go in `tests/<area>.rs`: one `mod` per BDD module/method, one
  `mod` per scenario, one `#[test]` per effect.
- Test names describe the effect, e.g.
  `scheduler::acquire::on_free_healthy_unit::returns_granted_with_settings`.
- `CLERK_HOME` redirects all clerk paths; tests build commands through
  `tests/common::TestEnv`, which sets it to a private tempdir.

## Commits
- Conventional Commits: `feat:`, `fix:`, `test:`, `docs:`, `chore:`,
  `refactor:`. One task per commit or fewer.

## Protocol
- `PROTOCOL` (`src/lib.rs`) is the wire contract between `clerk` clients and
  the daemon; the crate version is not. A client works with any daemon that
  speaks its protocol, whatever its version.
- Bump `PROTOCOL` when a change breaks the other side: a route or RPC method
  removed or renamed, a request or answer field removed, renamed or made
  required, or a field's meaning changed.
- Do not bump it for additive changes the other side tolerates: a new
  optional answer field, a new route, or a new optional request field that
  the client sends only when it is used (an old daemon refuses unknown
  fields, so it must never see one by default).
- A new answer enum variant or field is additive *because* clients parse
  leniently: unknown notice kinds read as `Unknown`, unknown fields are
  ignored, and a holder or dirty record stays a JSON value (`src/client/wire.rs`).
  Every new answer type must keep that: `deny_unknown_fields` belongs on
  requests only (`UnitSettingsInput`, not `UnitSettings`).
- A store vocabulary change (a new enum text or JSON shape in a row, migration
  or not) bumps `VOCABULARY_VERSION` (`src/store/mod.rs`): a binary older than
  its data refuses the database with `store_too_new`.

## Platform
- OS-specific code lives only in `src/platform/`. Callers never use
  `cfg(target_os)`, except to compile out a Linux-only feature.
- Both OS files expose the same functions with the same signatures.
- Every `unsafe` block has a `// SAFETY:` comment.
- An FFI struct that `libc` does not provide is `#[repr(C)]` and has a `const`
  assertion on its size.
- macOS-only dependencies go under the macOS target table
  (`[target.'cfg(target_os = "macos")'.dependencies]`).

## Website
- Site sources live in `site/`: the landing page, its assets, the mdBook
  config and theme, and the build and test scripts. The docs themselves stay
  in `docs/`.
- The landing page is plain HTML and CSS with no build step and no framework.
- Colours and font families are CSS custom properties, defined once in the
  `:root` of each stylesheet.
- Fonts are self-hosted woff2 files with their licence beside them. The page
  makes no third-party requests.
- Every `<img>` has alt text.
- Layouts work from 360 px wide up with no horizontal scroll.
- Links and asset paths are relative, so the site works under any prefix.
  Open Graph and canonical URLs are the exception.
- Scripts in `site/` are bash with `set -euo pipefail` and pass `shellcheck`.
- Tool versions are pinned once, at the top of `site/build.sh`; the Pages
  workflow reads them from there.
