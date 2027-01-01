"""Comprehensive self-tests verifying that all repo checks catch real regressions."""

from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent.parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import check_architecture
import check_docs
import check_privacy
import check_protected_branch
import check_release_changelog
import check_repo_integrity
from common import RepoContext, strip_rust_comments_and_strings


def make_temp_repo(files: dict[str, str | bytes]) -> tuple[tempfile.TemporaryDirectory[str], RepoContext]:
    tmp = tempfile.TemporaryDirectory()
    root = Path(tmp.name)
    rel_paths: list[str] = []
    for rel, content in files.items():
        target = root / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(content, bytes):
            target.write_bytes(content)
        else:
            target.write_text(content, encoding="utf-8")
        rel_paths.append(rel)
    return tmp, RepoContext(root=root, files=tuple(sorted(rel_paths)))


class PrivacyCheckTest(unittest.TestCase):
    def test_catches_absolute_home_windows_and_file_urls(self) -> None:
        self.assertTrue(check_privacy.scan_line("README.md", 1, "path = /home/alice/secret"))
        self.assertTrue(check_privacy.scan_line("README.md", 1, "/home/"))
        self.assertTrue(check_privacy.scan_line("README.md", 1, "path = /Users/alice/secret"))
        self.assertTrue(check_privacy.scan_line("README.md", 1, r"C:\Users\alice\Desktop"))
        self.assertTrue(check_privacy.scan_line("README.md", 1, "C:/Users/alice/Desktop"))
        self.assertTrue(check_privacy.scan_line("README.md", 1, "[doc](file:///Users/alice/a.md)"))
        self.assertEqual([], check_privacy.scan_line("README.md", 1, "https://example.com/home/page"))

    def test_catches_unallowlisted_tilde_paths_and_allows_explicit_ones(self) -> None:
        self.assertTrue(check_privacy.scan_line("Makefile", 1, "cp a.bin ~/Private/a.bin"))
        self.assertTrue(check_privacy.scan_line("src/bar.rs", 1, "~/"))
        self.assertEqual([], check_privacy.scan_line("README.md", 1, "approx ~1 MB RAM"))
        self.assertEqual([], check_privacy.scan_line("README.md", 1, "edit ~/.config/niri-bar/config.toml"))
        self.assertEqual([], check_privacy.scan_line(".github/workflows/main.yml", 1, "export PATH=~/.cargo/bin:$PATH"))

    def test_catches_parent_directory_escapes_only_when_leaving_repo(self) -> None:
        self.assertTrue(check_privacy.scan_line("Makefile", 1, "cat ../outside.txt"))
        self.assertTrue(check_privacy.scan_line("Makefile", 1, r"type ..\outside.txt"))
        self.assertTrue(check_privacy.scan_line("scripts/checks/a.sh", 1, "cd ../../../outside"))
        self.assertEqual(
            [],
            check_privacy.scan_line("scripts/checks/a.sh", 1, 'ROOT="$(cd "$(dirname "$0")/../.." && pwd)"'),
        )

    def test_catches_host_paths_but_allows_shebangs_and_urls(self) -> None:
        self.assertTrue(check_privacy.scan_line("Makefile", 1, "cat /opt/private/key"))
        self.assertTrue(check_privacy.scan_line("Makefile", 1, "echo /tmp/leak"))
        self.assertEqual([], check_privacy.scan_line("scripts/boxtest.sh", 1, "#!/usr/bin/env bash"))
        self.assertEqual([], check_privacy.scan_line("README.md", 1, "https://example.com/opt/page"))

    def test_catches_emails_and_secrets_with_allowlist(self) -> None:
        self.assertTrue(check_privacy.scan_line("README.md", 1, "mail alice@personal.dev"))
        self.assertTrue(check_privacy.scan_line("README.md", 1, "mailto:user+tag@proton.me"))
        self.assertEqual(
            [],
            check_privacy.scan_line(".github/workflows/main.yml", 1, "41898282+github-actions[bot]@users.noreply.github.com"),
        )
        self.assertTrue(check_privacy.scan_line("foo.txt", 1, "-----BEGIN OPENSSH PRIVATE KEY-----"))
        self.assertTrue(check_privacy.scan_line("foo.txt", 1, "token = ghp_" + "A" * 36))
        self.assertTrue(check_privacy.scan_line("foo.txt", 1, "key = sk-proj-" + "aB1_" * 10))
        self.assertTrue(check_privacy.scan_line("foo.txt", 1, "slack = xoxb-1234567890-abcdef"))

    def test_catches_forbidden_files_denylist_and_hermetic_test_probes(self) -> None:
        tmp, ctx = make_temp_repo({
            ".config/niri-bar/config.toml": "height = 30\n",
            "TODO.md": "notes\n",
            "debug.log": "hello\n",
            "notes.txt": "SuperSecretPersonalHandle\n",
            "binary.png": b"\x89PNG\x00/home/alice",
            "src/sample.rs": (
                "fn prod() {}\n"
                "#[cfg(test)]\n"
                "mod tests {\n"
                "    fn bad() { let _ = \"/var/lib/flatpak/exports\"; }\n"
                "    // comment mentioning /usr/share/pixmaps is ignored\n"
                "}\n"
            ),
        })
        try:
            (ctx.root / ".privacy-denylist").write_text("# comment\nSuperSecretPersonalHandle\n", encoding="utf-8")
            violations = check_privacy.run(ctx)
            joined = "\n".join(violations)
            self.assertIn(".config/niri-bar/config.toml", joined)
            self.assertIn("TODO.md", joined)
            self.assertIn("debug.log", joined)
            self.assertIn("notes.txt", joined)
            self.assertIn("hermetic-test", joined)
            self.assertNotIn("binary.png", joined)
            self.assertNotIn("/usr/share/pixmaps", joined)
        finally:
            tmp.cleanup()


class ArchitectureCheckTest(unittest.TestCase):
    def test_enforces_boundaries_singletons_and_hygiene(self) -> None:
        tmp, ctx = make_temp_repo({
            "ARCHITECTURE.md": "src/\n├── main.rs\n├── config.rs\n",
            "src/main.rs": (
                "fn run() {\n"
                "    crate::logger::emit(\"INFO\", \"tag\", \"bad\");\n"
                "    let _ = zbus::Connection::system();\n"
                "    let _ = tokio::runtime::Runtime::new();\n"
                "    let _ = include_str!(\"../.config/niri-bar/config.toml\");\n"
                "}\n"
                "#[cfg(test)]\n"
                "mod tests {\n"
                "    #[ignore]\n"
                "    #[test]\n"
                "    fn skipped() {}\n"
                "}\n"
            ),
            "src/config.rs": "use gtk::prelude::*;\n",
            "src/logger.rs": "pub fn emit() { eprintln!(\"boom\"); }\n",
            "src/undocumented.rs": "fn ok() {}\n",
        })
        try:
            violations = check_architecture.run(ctx)
            joined = "\n".join(violations)
            self.assertIn("undocumented.rs", joined)
            self.assertIn("logger::emit()", joined)
            self.assertIn("eprint!/eprintln! is forbidden in logger.rs", joined)
            self.assertIn("zbus::Connection::system()", joined)
            self.assertIn("ad-hoc Tokio runtime", joined)
            self.assertIn("pure core module must not depend on GTK", joined)
            self.assertIn("#[ignore]", joined)
            self.assertIn("include_str!", joined)
        finally:
            tmp.cleanup()

    def test_forbids_signal_subscriptions_without_timeout(self) -> None:
        source = "async fn f() { zbus::MessageStream::for_match_rule(rule, &conn, None).await; }\n"
        tmp, ctx = make_temp_repo(
            {"ARCHITECTURE.md": "bad.rs dbus.rs\n", "src/bad.rs": source, "src/dbus.rs": source}
        )
        try:
            violations = check_architecture.run(ctx)
            self.assertEqual(1, len(violations), violations)
            self.assertIn("src/bad.rs: MessageStream::for_match_rule has no timeout", violations[0])
        finally:
            tmp.cleanup()

    def test_forbids_titles_in_log_macros(self) -> None:
        source = (
            "fn bad() { log_info!(\n    \"tray\",\n    \"Found {:?}\",\n    item.title\n); }\n"
        )
        ok = (
            'fn good() { log_info!("tray", "Found {}", item.id); let t = item.title; }\n'
            'fn also_good() { log_warn!("tray", "No title set"); }\n'
        )
        tmp, ctx = make_temp_repo({"ARCHITECTURE.md": "bad.rs ok.rs\n", "src/bad.rs": source, "src/ok.rs": ok})
        try:
            violations = check_architecture.run(ctx)
            self.assertEqual(1, len(violations), violations)
            self.assertIn("src/bad.rs: titles must never be passed", violations[0])
        finally:
            tmp.cleanup()

    def test_scans_production_code_after_test_only_items(self) -> None:
        source = (
            "#[cfg(test)]\n"
            "use std::sync::atomic::Ordering;\n"
            "fn live() { let _ = zbus::Connection::system(); }\n"
            "#[cfg(test)]\n"
            "mod tests { fn t() { let _ = tokio::runtime::Runtime::new(); } }\n"
        )
        tmp, ctx = make_temp_repo({"ARCHITECTURE.md": "service.rs\n", "src/service.rs": source})
        try:
            violations = check_architecture.run(ctx)
            self.assertEqual(1, len(violations), violations)
            self.assertIn("zbus::Connection::system()", violations[0])
        finally:
            tmp.cleanup()

    def test_masking_handles_urls_raw_strings_chars_and_lifetimes(self) -> None:
        source = (
            'let a = "https://example.com/{"; keep_one();\n'
            'let b = r#"quote " and // slashes"#; keep_two();\n'
            "let c = '\"'; let d = '{'; keep_three::<'static>();\n"
            "/* outer /* nested */ hidden() */ keep_four(); // hidden()\n"
        )
        code = strip_rust_comments_and_strings(source)
        self.assertEqual(len(source), len(code))
        for kept in ("keep_one", "keep_two", "keep_three::<'static>", "keep_four"):
            self.assertIn(kept, code)
        for hidden in ("example.com", "slashes", "hidden", "{"):
            self.assertNotIn(hidden, code)


class RepoIntegrityCheckTest(unittest.TestCase):
    def test_catches_gtk3_regression_and_missing_guard_step(self) -> None:
        tmp, ctx = make_temp_repo({
            "Cargo.toml": '[package]\nrust-version = "1.93"\n',
            "niri-bar.spec": "BuildRequires:  rust >= 1.89\nBuildRequires: pkgconfig(gtk3)\n",
            "niri-bar-dev.spec": "BuildRequires:  rust >= 1.93\nBuildRequires: pkgconfig(gtk4)\nBuildRequires: pkgconfig(gtk4-layer-shell-0)\nRequires:       gtk4\nRequires:       gtk4-layer-shell\nRecommends: pipewire-pulseaudio\n",
            "scripts/boxtest.sh": 'IMAGE="${IMAGE:-ubuntu:24.04}"\napt install libgtk-3-dev\n',
            "README.md": "Requires gtk3\n",
            ".github/workflows/dev.yml": "runs-on: ubuntu-latest\n",
            ".github/workflows/main.yml": "runs-on: ubuntu-26.04\n",
            ".github/workflows/other.yml": "runs-on: ubuntu-26.04\n",
        })
        try:
            violations = check_repo_integrity.run(ctx)
            joined = "\n".join(violations)
            self.assertIn("niri-bar.spec must not reference gtk3", joined)
            self.assertIn("boxtest.sh must not reference ubuntu:24.04", joined)
            self.assertIn("README.md must not reference gtk3", joined)
            self.assertIn("dev.yml must not use runs-on: ubuntu-latest", joined)
            self.assertIn("scripts/checks/run.py", joined)
            self.assertIn("dev.yml must run the script tests", joined)
            self.assertIn("niri-bar.spec must build-require rust >= 1.93", joined)
            self.assertNotIn("niri-bar-dev.spec must build-require rust", joined)
        finally:
            tmp.cleanup()


class DocsCheckTest(unittest.TestCase):
    def test_catches_broken_links_and_unknown_make_targets(self) -> None:
        tmp, ctx = make_temp_repo({
            "Makefile": "test:\n\t@echo ok\n",
            "AGENTS.md": "See [missing](no/such/file.md) and run `make nonexistent` and `make test`.\n",
            "ARCHITECTURE.md": "See [site](https://example.com) and [makefile](Makefile).\n",
        })
        try:
            violations = check_docs.run(ctx)
            joined = "\n".join(violations)
            self.assertIn("no/such/file.md", joined)
            self.assertIn("make nonexistent", joined)
            self.assertNotIn("make test", joined)
            self.assertNotIn("https://example.com", joined)
        finally:
            tmp.cleanup()


class ReleaseChangelogCheckTest(unittest.TestCase):
    def test_requires_changelog_section_when_cargo_version_changes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def git(*args: str) -> str:
                return subprocess.check_output(["git", *args], cwd=root, text=True).strip()

            git("init", "-q")
            git("config", "user.name", "Test")
            git("config", "user.email", "test@example.com")

            (root / "Cargo.toml").write_text('[package]\nname = "demo"\nversion = "0.1.0"\n', encoding="utf-8")
            (root / "CHANGELOG.md").write_text("# Changelog\n\n## 0.1.0\n\n### New\n- Initial release.\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-q", "-m", "initial")
            base = git("rev-parse", "HEAD")

            # 1. No version change -> allowed
            (root / "README.md").write_text("hello\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-q", "-m", "docs")
            no_bump = git("rev-parse", "HEAD")
            self.assertEqual([], check_release_changelog.check_ref_update(root, "refs/heads/main", no_bump, base))

            # 2. Version bumped without CHANGELOG section -> blocked
            (root / "Cargo.toml").write_text('[package]\nname = "demo"\nversion = "0.1.1"\n', encoding="utf-8")
            git("add", ".")
            git("commit", "-q", "-m", "bump without changelog")
            bump_missing = git("rev-parse", "HEAD")
            errors = check_release_changelog.check_ref_update(root, "refs/heads/main", bump_missing, base)
            self.assertEqual(1, len(errors))
            self.assertIn("0.1.1", errors[0])

            # 3. Version bumped WITH matching CHANGELOG section -> allowed
            (root / "CHANGELOG.md").write_text(
                "# Changelog\n\n## 0.1.1\n\n### Maintenance\n- Fixed a bug.\n\n## 0.1.0\n\n### New\n- Initial release.\n",
                encoding="utf-8",
            )
            git("add", ".")
            git("commit", "-q", "-m", "add changelog")
            bump_with_changelog = git("rev-parse", "HEAD")
            self.assertEqual(
                [],
                check_release_changelog.check_ref_update(root, "refs/heads/main", bump_with_changelog, base),
            )


class ProtectedBranchCheckTest(unittest.TestCase):
    def test_blocks_commit_on_main_and_allows_dev_and_detached_head(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def git(*args: str) -> str:
                return subprocess.check_output(["git", *args], cwd=root, text=True).strip()

            git("init", "-q", "-b", "main")
            git("config", "user.name", "Test")
            git("config", "user.email", "test@example.com")
            (root / "README.md").write_text("hi\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-q", "-m", "initial")

            # On main -> blocked
            errors = check_protected_branch.check_commit(root)
            self.assertEqual(1, len(errors))
            self.assertIn("main", errors[0])

            # On dev -> allowed
            git("checkout", "-q", "-b", "dev")
            self.assertEqual([], check_protected_branch.check_commit(root))

            # Detached HEAD -> allowed
            head_sha = git("rev-parse", "HEAD")
            git("checkout", "-q", "--detach", head_sha)
            self.assertEqual([], check_protected_branch.check_commit(root))

    def test_blocks_push_to_main_and_allows_dev_and_tags(self) -> None:
        oid_a = "a" * 40
        oid_b = "b" * 40

        self.assertEqual(
            [],
            check_protected_branch.check_push_refs([f"refs/heads/dev {oid_a} refs/heads/dev {oid_b}"]),
        )
        self.assertEqual(
            [],
            check_protected_branch.check_push_refs([f"refs/tags/v0.6.2 {oid_a} refs/tags/v0.6.2 {'0' * 40}"]),
        )
        self.assertEqual(
            1,
            len(check_protected_branch.check_push_refs([f"refs/heads/main {oid_a} refs/heads/main {oid_b}"])),
        )
        self.assertEqual(
            1,
            len(check_protected_branch.check_push_refs([f"refs/heads/dev {oid_a} refs/heads/main {oid_b}"])),
        )


if __name__ == "__main__":
    unittest.main()
