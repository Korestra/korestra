# Contributing

Thank you for helping. Bugs and ideas go in the issue tracker; changes come as
pull requests against `main`.

## Building and testing

You need the Rust toolchain that `rust-toolchain.toml` names, Node 26 and
PostgreSQL 18 (`initdb`, `pg_ctl` and `postgres` on the `PATH`, or under
`/usr/lib/postgresql/18/bin`). The tests start their own throwaway clusters on
free ports; they never touch a database you run.

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

cd apps/web
npm ci
npm run typecheck
npm test
npm run build
npm run test:e2e     # builds and starts the program against a throwaway cluster
```

`docs/configuration.md` is generated from the settings catalog; after changing
a setting, run `cargo test -p korestra --test configuration_doc_test -- --ignored`.

## What a change keeps

- A model proposes; code validates. A quote is checked against the exact bytes
  it claims to come from, and nothing is published without the checks in
  `docs/design/`.
- Text read from a source is data, never an instruction.
- Authorization comes before retrieval, and again before delivery.
- Every row carries its tenant and principal, also without sign-in.
- Extension points get neutral names and a default that fits one project.

## Sign-off

Every commit carries a `Signed-off-by:` line (`git commit -s`): you certify the
[Developer Certificate of Origin](https://developercertificate.org/) for it.
Contributions are licensed under the Apache License, Version 2.0.
