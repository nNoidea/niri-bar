# Agent Guidelines & Rules

## Architecture & Invariants

Before modifying concurrency, D-Bus, GTK lifecycles, module boundaries, or adding new features, read [ARCHITECTURE.md](ARCHITECTURE.md). Non-negotiable invariants:

- **1 + 1 + 1 threading contract:** Never run blocking filesystem/IPC/D-Bus/decode work on the GTK main thread, never call blocking `std::fs` directly inside `async fn` on the single Tokio worker, and never `.await` `spawn_blocking` inline inside an IPC/D-Bus stream loop.
- **Pure core / thin GTK shell:** Keep state machines, parsers, geometry, and viewport math GTK-free and unit-tested without a display. Never hold `RefCell` borrows across GTK calls that emit signals or close windows.
- **One lifecycle & shutdown primitive:** Use `crate::runtime::StopSignal` and implement `Drop` -> `shutdown()` on every background module/service (never on `Clone` wrappers like `SharedModules`).
- **Single source of truth & bounded resources:** No shadow caches that diverge from shared state, no fabricated startup readings, cap every cache by both entries and bytes, and validate/cap all untrusted inputs.
- **Consistent hygiene:** Use `log_*!` macros (never raw `crate::logger::emit`), keep internal items private/`pub(crate)`, and keep tests 100% hermetic without live-host probes.

## Test-Driven Development (TDD)

Always follow Test-Driven Development (TDD) for any code changes, bug fixes, and new features:

1. **Red (Write a failing test first)**: Before modifying or adding production code, write a unit/integration test that clearly captures the requirement or reproduces the bug. Verify that `cargo test` fails for the expected reason.
2. **Green (Make it pass)**: Write the necessary code changes to make the test pass.
3. **Verify & Refactor**: Run `cargo test` to ensure all tests pass and no regressions are introduced. Keep the code clean and well-structured.
   Every change or fix must be accompanied by or verified with tests in this manner.

## Privacy & Hermetic Testing (No Personal Info Leakage)

Never include, probe, or leak personal information, host-specific paths, or personally installed applications in code, comments, or tests:

- **No live host checks**: Never write tests that check for the existence of applications, flatpaks, or files on my personal computer (e.g. probing `/var/lib/flatpak/exports/...`, `~/.local/share/...`, or live third-party application IDs).
- **Hermetic tests only**: All tests must be 100% self-contained and pass in any clean environment or CI runner (e.g. GitHub Actions). Always use isolated temporary directories (such as `TestTempDir`), mock fixtures, and generic synthetic app IDs (e.g. `org.example.App`, `org.example.ScalableApp`).
- **No personal identifiers**: Never hardcode personal usernames, machine-specific paths, or personal configuration details into tracked repository files.

## Build & Installation

To check whether the changes you made are working or not, build and install using the makefile. We build to see if the compiler says everything is okay or not.

## Git: Commits & Pushes

Never commit or push for me. Make the changes, verify them per the rules above, and then stop: staging (`git add`), committing, and pushing are mine to do. Read-only inspection commands (`git status`, `git diff`, `git log`, `git fetch`, etc.) are fine. You may suggest a commit message or the exact commands I can run, but only do it yourself if I explicitly ask in that session.

### Release Notes (`CHANGELOG.md`) & Version Bumps

Release notes are generated during GitHub Actions CI releases (`.github/workflows/main.yml` and `.github/workflows/dev.yml`) by `scripts/generate_changelog.py`, which extracts the `## X.Y.Z` section matching `Cargo.toml`'s `version` from `CHANGELOG.md` (falling back to git commit subjects only if no matching section exists).

When bumping `version` in `Cargo.toml` or preparing a release push:

1. Update `version` in `Cargo.toml` and sync `Cargo.lock` (`cargo check --all-targets`) so CI's `--locked` builds pass.
2. Review changes since the previous release tag (`git log <prev_tag>..HEAD`) and add or update the matching `## X.Y.Z` section at the top of `CHANGELOG.md` using only these two subsections (omit whichever is empty):
   - `### New`: new features and noticeable user-facing improvements (e.g. lower RAM usage, faster performance, visible UX improvements).
   - `### Maintenance`: bug fixes, library/dependency updates, and internal hardening that users generally won't directly see.
3. Omit non-user-facing changes (README edits, CI/workflow tweaks, test-only changes) from `CHANGELOG.md`.
4. Suggest a concise commit message and the exact `git add` / `git commit` / `git push` commands without running them unless explicitly asked.

## Dotfiles & Configurations

- If a local gitignored `.config/` directory with symlinked dotfiles (`niri/` and/or `niri-bar/`) is present in the repo root, you may inspect it to understand the local setup. 
- When updating `resources/config.default.toml` or `resources/style.default.css`, also apply the matching changes to `.config/niri-bar/` if that local symlink exists.
- Never make changes to `.config/niri/` without asking first.

## Logging & Debugging

We have implemented logging for when this project crashes etc. Use the logging mechanism to debug stuff when I talk about a problem like a crash or something else instead of guessing what the probable cause of the problem is. The logging also includes stuff like monitor plugins and app focus etc. Read [src/logger.rs](src/logger.rs) to understand more if you need. Read the journal log together with other system logs that happen around the same time as our `niri-bar` logs to figure out what might have caused a problem or a reaction. Read stuff like monitor plugin etc. by Niri itself or other logs that happened at the same time or around the same time with our `niri-bar` to deduce what's going on.
