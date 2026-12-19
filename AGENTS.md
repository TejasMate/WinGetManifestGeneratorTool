# Instructions for AI coding assistants

Read this before you change anything in this repository. These rules come
from the maintainer and override your defaults.

## Git

- Work in the existing clone only. Never create another clone, worktree or
  branch, and never touch other folders next to it.
- Commit on `main` only. The maintainer pushes and merges by hand. If you
  can push, say so and wait; do not push unless asked.
- Never force-push, rewrite published history or delete anything without
  asking first.
- Commits are authored as the maintainer (`Tejas Mate <tejasmate@zoho.com>`).
  Never add an assistant as author or co-author. No `Co-Authored-By`,
  session or tool-name lines in commit messages, code, comments or docs.
- Do not name other projects or people for credit anywhere in the
  repository. Any thanks note belongs in the README, written by the
  maintainer.
- Write commit messages in plain words: a short summary line, then what and
  why.
- If you are unsure what to do, ask. Do not guess on anything destructive
  or outward-facing.

## Before every commit

1. `cargo update`, then review what changed. Direct dependencies in
   `Cargo.toml` stay on their latest release; check with
   `cargo update --dry-run --verbose`.
2. `cargo fmt --check`
3. `cargo build --locked --workspace`
4. `cargo test --locked --workspace`
5. `cargo clippy --locked --workspace --all-targets -- -D warnings`
6. Add a line to `CHANGELOG.md` under `[Unreleased]` for anything a user
   would notice.

Run builds and tests that take more than a minute in the background and keep
working; do not poll or sleep.

## GitHub Actions

- Use the latest release of every action, pinned to its full commit SHA with
  the version in a trailing comment (`uses: owner/name@<sha> # v1.2.3`).
- Before you touch a workflow, look up the latest release and its commit
  (`gh api repos/<owner>/<name>/releases/latest`). Update every workflow
  file, not just the one you are editing.
- Give each workflow the smallest `permissions:` it needs.

## Rust practice

- Edition and `rust-version` come from `Cargo.toml`; do not use features
  newer than that.
- Return errors with `anyhow` and `.context(...)` in application code; do
  not `unwrap` or `expect` on input from files, the network or the user.
  `expect` is fine for a fixed pattern that cannot fail (a constant regex).
- Take `&Path` and `&str` in function arguments, not `&PathBuf` or
  `&String`.
- Write output files to a temporary file and rename it over the target, so
  a crash never leaves a half-written file.
- Add a test for every bug fix and every new rule. Keep tests free of
  network access and of the real winget-pkgs checkout; use temporary
  directories under `std::env::temp_dir()`.
- Keep functions small. When a function takes many arguments, group them in
  a struct.
- Never log or print a token, and never put one in a URL, an error message
  or a test.
- Keep `cargo clippy -- -D warnings` and `cargo fmt --check` clean. Do not
  add `#[allow(...)]` to silence a warning you can fix.

## Layout

- `src/engine/` holds the manifest engine (analysis, download, GitHub,
  manifests, commands). `src/commands/` and the loose files in `src/` hold
  the update pipeline. Put new pipeline code beside the file it extends.
- Source rules for packages on ordinary websites live in `rules/`.
- Docs live in `docs/`; the changelog is `CHANGELOG.md`.
