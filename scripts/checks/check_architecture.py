"""Check architectural invariants, module boundaries, and Rust hygiene rules."""

from __future__ import annotations

import re

from common import RepoContext, strip_rust_comments, strip_rust_comments_and_strings

# Modules that must remain 100% GTK/GDK/layer-shell free (pure core).
PURE_CORE_FILES = {
    "src/config.rs",
    "src/runtime.rs",
    "src/icon/asar.rs",
    "src/niri/model.rs",
    "src/niri/state.rs",
    "src/niri/viewport.rs",
    "src/modules/tray/protocol.rs",
    "src/modules/tray/types.rs",
}

GTK_IMPORT_RE = re.compile(
    r"\b(?:gtk|gdk|gtk4|gdk4|gtk4_layer_shell)\s*::",
)

RAW_LOGGER_EMIT_RE = re.compile(r"\blogger::emit\s*\(")
LOGGER_EPRINT_RE = re.compile(r"\beprint(?:ln)?!\s*\(")
SYSTEM_DBUS_RE = re.compile(r"\bzbus::Connection::system\s*\(")
TOKIO_RUNTIME_RE = re.compile(
    r"\btokio::runtime::(?:Builder::new_(?:current_thread|multi_thread)|Runtime::new)\s*\("
)
IGNORE_TEST_RE = re.compile(r"#\[ignore(?:\s*\([^\)]*\))?\]")
INCLUDE_CONFIG_RE = re.compile(r'include_str!\s*\(\s*"(?:\.\./)*\.config')


def _prod_section(source: str) -> str:
    """Return the portion of a Rust file before `#[cfg(test)]`."""
    marker = re.search(r"#\[cfg\(test\)\]", source)
    return source[:marker.start()] if marker else source


def run(ctx: RepoContext) -> list[str]:
    violations: list[str] = []

    # 1. Verify ARCHITECTURE.md exists and documents every top-level entry in src/.
    arch_text = ctx.read_text("ARCHITECTURE.md")
    if arch_text is None:
        violations.append("[architecture] Missing ARCHITECTURE.md at repository root")
    else:
        src_dir = ctx.root / "src"
        if src_dir.is_dir():
            for entry in sorted(src_dir.iterdir()):
                if entry.name.startswith("."):
                    continue
                expected = f"{entry.name}/" if entry.is_dir() else entry.name
                if expected not in arch_text:
                    violations.append(
                        f"[architecture] ARCHITECTURE.md must document top-level src entry '{expected}'"
                    )

    # 2. Scan all Rust source files for architectural & hygiene invariants.
    for rel in ctx.files:
        if not (rel.startswith("src/") and rel.endswith(".rs")):
            continue
        raw = ctx.read_text(rel)
        if raw is None:
            continue

        code = strip_rust_comments(raw)
        code_no_strings = strip_rust_comments_and_strings(raw)
        prod_code = strip_rust_comments_and_strings(_prod_section(raw))

        # Single logging macro surface
        if rel != "src/logger.rs" and RAW_LOGGER_EMIT_RE.search(code_no_strings):
            violations.append(
                f"[architecture] {rel}: raw logger::emit() is forbidden outside src/logger.rs; use log_*! macros"
            )

        # No panicking eprint!/eprintln! in logger.rs (broken stderr would abort inside panic hook)
        if rel == "src/logger.rs" and LOGGER_EPRINT_RE.search(prod_code):
            violations.append(
                f"[architecture] {rel}: eprint!/eprintln! is forbidden in logger.rs; use non-panicking writeln!(stderr)"
            )

        # Single shared system D-Bus connection
        if rel != "src/dbus.rs" and SYSTEM_DBUS_RE.search(prod_code):
            violations.append(
                f"[architecture] {rel}: zbus::Connection::system() is forbidden outside src/dbus.rs; use crate::dbus::system_bus()"
            )

        # Single shared Tokio runtime
        if rel != "src/runtime.rs" and TOKIO_RUNTIME_RE.search(prod_code):
            violations.append(
                f"[architecture] {rel}: ad-hoc Tokio runtime creation is forbidden outside src/runtime.rs; use crate::runtime"
            )

        # Pure core GTK-free boundary
        if rel in PURE_CORE_FILES and GTK_IMPORT_RE.search(code_no_strings):
            violations.append(
                f"[architecture] {rel}: pure core module must not depend on GTK/GDK/layer-shell"
            )

        # No #[ignore] tests
        if IGNORE_TEST_RE.search(code):
            violations.append(
                f"[testing] {rel}: #[ignore] tests are forbidden; fix or remove them"
            )

        # No include_str! on gitignored .config/
        if INCLUDE_CONFIG_RE.search(code):
            violations.append(
                f"[architecture] {rel}: must not include_str! gitignored .config/ paths"
            )

    return violations
