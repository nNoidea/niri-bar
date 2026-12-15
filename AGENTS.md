# niri-bar

Wayland status bar and spatial window taskbar for Niri (Rust, GTK4 + `gtk4-layer-shell`,
Tokio `1+1+1` runtime, Niri IPC, `zbus`, PulseAudio).

## Build, Test & Install

- Fast compile check: `make check`
- Targeted Rust test(s): `cargo test <test_name>`
- Repo-wide guards (privacy, architecture, integrity, docs + self-tests): `make guard`
- Full quality gate (`guard` + script tests + `fmt` + `clippy` + `cargo test`): `make test`
- Build & install locally: `make build` / `make install`
- Clean Ubuntu container verification: `make boxtest`
- Check [Makefile](Makefile) for canonical commands before inventing your own. `make test` runs automatically on `pre-commit` and `pre-push` (plus the `CHANGELOG.md` release check on `pre-push`).

## Enforce Programmatically First (Mandatory)

Prefer deterministic, mechanical checks over prose rules. Whenever you fix a bug, change a convention, or solve a recurring problem with the user, also think: **"How can we enforce this automatically so regressions or AI hallucinations can never reintroduce it?"**

- Add a targeted hermetic regression test in `src/` (red -> green -> verify) for every bug fix and behavior change.
- Drop a new `check_<name>.py` (with matching self-tests in [test_checks.py](scripts/checks/test_checks.py)) under [scripts/checks/](scripts/checks/) — [run.py](scripts/checks/run.py) auto-discovers and runs every self-test and check with zero wiring.
- Only add prose to `AGENTS.md` when a rule genuinely cannot be enforced programmatically.

## Verification & Debugging Protocol

Never assume code compiles or passes — **always confirm your change works before finishing** (`make test`, and `make install` when verifying live desktop behavior).

- **Log-first debugging**: Never guess causes of crashes, hotplug glitches, or focus issues. Read [src/logger.rs](src/logger.rs) and correlate `niri-bar` logs with `journalctl` / Niri system logs around the same timestamp.

## Architecture & Conventions (Mandatory)

Read [ARCHITECTURE.md](ARCHITECTURE.md) before modifying concurrency, D-Bus, GTK lifecycles, module boundaries, or adding new features. Core invariants are mechanically enforced by [scripts/checks/](scripts/checks/) and Cargo/Clippy lints inside `make test`.

## Workflow Rules (Non-Automatable)

- **Git**: Never stage, commit, or push unless explicitly asked in that session. Verify changes, then suggest the commit message and exact `git` commands.
- **Releases (`CHANGELOG.md`)**: When bumping `[package].version` in [Cargo.toml](Cargo.toml), sync `Cargo.lock` (`cargo check --all-targets`) and add a matching `## X.Y.Z` section at the top of [CHANGELOG.md](CHANGELOG.md) using only `### New` and/or `### Maintenance` (omit empty subsections and non-user-facing README/CI/test edits).
- **Local dotfiles**: If the gitignored `.config/` symlink directory exists, mirror edits to `resources/config.default.toml` or `resources/style.default.css` into `.config/niri-bar/`. Never modify `.config/niri/` without asking first.
