import pathlib
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent


class RepoIntegrityTests(unittest.TestCase):
    def test_packaging_and_docs_require_gtk4(self) -> None:
        for spec_name in ("niri-bar.spec", "niri-bar-dev.spec"):
            content = (ROOT / spec_name).read_text(encoding="utf-8")
            self.assertIn("pkgconfig(gtk4)", content, f"{spec_name} must build-require pkgconfig(gtk4)")
            self.assertIn(
                "pkgconfig(gtk4-layer-shell-0)",
                content,
                f"{spec_name} must build-require pkgconfig(gtk4-layer-shell-0)",
            )
            self.assertIn("Requires:       gtk4", content, f"{spec_name} must require gtk4")
            self.assertIn(
                "Requires:       gtk4-layer-shell",
                content,
                f"{spec_name} must require gtk4-layer-shell",
            )
            self.assertNotIn("gtk3", content, f"{spec_name} must not reference gtk3")
            self.assertNotIn("gtk+-3.0", content, f"{spec_name} must not reference gtk+-3.0")
            self.assertNotIn("pipewire-utils", content, f"{spec_name} must not recommend pipewire-utils")
            self.assertIn("pipewire-pulseaudio", content, f"{spec_name} must recommend pipewire-pulseaudio")

        boxtest = (ROOT / "scripts/boxtest.sh").read_text(encoding="utf-8")
        self.assertIn("libgtk-4-dev libgtk4-layer-shell-dev", boxtest)
        self.assertNotIn("libgtk-3-dev", boxtest)
        self.assertNotIn("ubuntu:24.04", boxtest)
        self.assertIn('IMAGE="${IMAGE:-ubuntu:26.04}"', boxtest)
        self.assertNotIn("sudo -E", boxtest)
        self.assertIn("sudo mkdir -p /usr/local/cargo /usr/local/rustup", boxtest)

        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        self.assertNotIn("gtk3", readme.lower())
        self.assertIn("gtk4", readme)
        self.assertIn("gtk4-layer-shell", readme)

    def test_ci_workflows_target_ubuntu_26_04(self) -> None:
        workflows_dir = ROOT / ".github/workflows"
        for name in ("dev.yml", "main.yml", "other.yml"):
            content = (workflows_dir / name).read_text(encoding="utf-8")
            self.assertIn("runs-on: ubuntu-26.04", content, f"{name} must specify ubuntu-26.04")
            self.assertNotIn("runs-on: ubuntu-latest", content, f"{name} must not use ubuntu-latest")
            self.assertNotIn("archive.ubuntu.com/ubuntu/pool/universe/g/gtk4-layer-shell", content)
            self.assertIn("libgtk-4-dev libgtk4-layer-shell-dev", content)

    def test_ci_workflows_bypass_azure_apt_mirror(self) -> None:
        workflows_dir = ROOT / ".github/workflows"
        for name in ("dev.yml", "main.yml", "other.yml"):
            content = (workflows_dir / name).read_text(encoding="utf-8")
            self.assertIn("azure\\.archive\\.ubuntu\\.com", content)
            self.assertIn("archive.ubuntu.com", content)
            self.assertIn("Acquire::http::Timeout", content)

    def test_no_include_str_on_gitignored_paths(self) -> None:
        forbidden = (
            'include_str!("../../../.config',
            'include_str!("../../.config',
            'include_str!("../.config',
            'include_str!(".config',
        )
        for rs_file in (ROOT / "src").rglob("*.rs"):
            text = rs_file.read_text(encoding="utf-8")
            for pat in forbidden:
                self.assertNotIn(pat, text, f"{rs_file} must not include_str! gitignored .config")


if __name__ == "__main__":
    unittest.main()
