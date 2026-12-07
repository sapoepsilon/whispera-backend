# Contributing

Thanks for helping. Before you open a pull request:

- Run the checks in `.github/workflows/ci.yml` (cargo fmt/clippy/test; for
  `cloudflare/relay`, `npm run typecheck` and `npm test`).
- Run `git config core.hooksPath .githooks` once: the `commit-msg` hook runs
  `scripts/check-commit-text.sh`, which CI also runs on every PR.
- Keep the server default-closed: no route may skip account or device auth
  except `/v1/health` (enforced by `crates/server/tests/default_closed.rs`).
- Never log secrets, bearer tokens, APNs keys, full APNs device tokens or relay
  ciphertext.

## Contributor License Agreement (CLA)

The project is dual-licensed: AGPL-3.0 for everyone, plus commercial licenses
sold by the copyright holder (see [COMMERCIAL.md](COMMERCIAL.md)). To keep that
possible, every contributor must sign a CLA that grants the copyright holder
the right to relicense their contribution. You keep the copyright to your work.

We will ask you to sign the CLA on your first pull request; it cannot be merged
until it is signed.
