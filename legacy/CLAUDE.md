# Legacy TypeScript backend: archived, do not extend

This directory is the pre-Rust Fastify/TypeScript backend, kept for reference only. It is not
built, tested or deployed (`.dockerignore` excludes `legacy/`; root CI does not run it). See
`README.md` here for what was ported.

- Make new backend changes in the Rust workspace at the repository root (`crates/`), not here.
- Root rules apply: see `../CONTRIBUTING.md` (default-closed auth, never log secrets).
- `llms.txt` describes the API as it was; `package.json` is the source of truth for the stack.
- Planning docs, agent briefs and result reports that used to live here were removed; they are
  in git history (last present at `440ae08`).
