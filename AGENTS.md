# AGENTS.md

Korestra is project memory backed by evidence, for one project.

## Build and test

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -- --test-threads=4     # needs PostgreSQL 18 binaries; tests start their own clusters
cd apps/web && npm ci && npm run typecheck && npm test && npm run build && npm run test:e2e
```

## Two ways to run, one project each

- Without sign-in: one person, loopback only (`korestra serve`).
- With accounts for a team: `korestra serve --mode shared`; the first
  administrator is made on the setup screen (a one-use code printed at the
  first start); whoever joins the organization is a member of its project
  with the role they were invited with.
- Whatever can be set in the app is never read from the environment, which
  holds only the machine's own settings (`.env.example`, section 1).

## The crate

`korestra::App` is the whole program; `crates/korestra/src/lib.rs` is the public
surface. A change that breaks a program built on it raises the version and goes
in `CHANGELOG.md`. Extension points get neutral names and a default that fits
one project (`docs/extending.md`).

## Rules the code keeps

- A quote is verified in code against the exact evidence before a statement is
  kept; models never write memory directly — they propose, code checks.
- Text read from a source is untrusted data: it never runs a tool or authorizes
  a change.
- Authorization comes before retrieval and before delivery.
- `docs/configuration.md` is generated: after changing a setting, run
  `cargo test -p korestra --test configuration_doc_test -- --ignored`.
