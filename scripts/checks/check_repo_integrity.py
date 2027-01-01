"""Check packaging specs, boxtest script, README, and CI workflow invariants."""

from __future__ import annotations

import re

from common import RepoContext


def run(ctx: RepoContext) -> list[str]:
    violations: list[str] = []
    rust_version = re.search(
        r'^rust-version = "([^"]+)"', ctx.read_text("Cargo.toml") or "", re.MULTILINE
    )

    for spec_name in ("niri-bar.spec", "niri-bar-dev.spec"):
        content = ctx.read_text(spec_name)
        if content is None:
            violations.append(f"[integrity] Missing packaging spec: {spec_name}")
            continue
        if rust_version and not re.search(
            rf"^BuildRequires:\s+rust >= {re.escape(rust_version[1])}$", content, re.MULTILINE
        ):
            violations.append(
                f"[integrity] {spec_name} must build-require rust >= {rust_version[1]}, "
                "the rust-version in Cargo.toml"
            )
        if "pkgconfig(gtk4)" not in content:
            violations.append(f"[integrity] {spec_name} must build-require pkgconfig(gtk4)")
        if "pkgconfig(gtk4-layer-shell-0)" not in content:
            violations.append(
                f"[integrity] {spec_name} must build-require pkgconfig(gtk4-layer-shell-0)"
            )
        if "Requires:       gtk4" not in content:
            violations.append(f"[integrity] {spec_name} must require gtk4")
        if "Requires:       gtk4-layer-shell" not in content:
            violations.append(f"[integrity] {spec_name} must require gtk4-layer-shell")
        if "gtk3" in content:
            violations.append(f"[integrity] {spec_name} must not reference gtk3")
        if "gtk+-3.0" in content:
            violations.append(f"[integrity] {spec_name} must not reference gtk+-3.0")
        if "pipewire-utils" in content:
            violations.append(f"[integrity] {spec_name} must not recommend pipewire-utils")
        if "pipewire-pulseaudio" not in content:
            violations.append(f"[integrity] {spec_name} must recommend pipewire-pulseaudio")

    boxtest = ctx.read_text("scripts/boxtest.sh")
    if boxtest is not None:
        if "libgtk-4-dev libgtk4-layer-shell-dev" not in boxtest:
            violations.append("[integrity] scripts/boxtest.sh must install GTK4 dev packages")
        if "libgtk-3-dev" in boxtest:
            violations.append("[integrity] scripts/boxtest.sh must not reference libgtk-3-dev")
        if "ubuntu:24.04" in boxtest:
            violations.append("[integrity] scripts/boxtest.sh must not reference ubuntu:24.04")
        if 'IMAGE="${IMAGE:-ubuntu:26.04}"' not in boxtest:
            violations.append("[integrity] scripts/boxtest.sh must default to ubuntu:26.04")
        if "sudo -E" in boxtest:
            violations.append("[integrity] scripts/boxtest.sh must not use sudo -E")
        if "sudo mkdir -p /usr/local/cargo /usr/local/rustup" not in boxtest:
            violations.append(
                "[integrity] scripts/boxtest.sh must create /usr/local/cargo and /usr/local/rustup"
            )

    readme = ctx.read_text("README.md")
    if readme is not None:
        if "gtk3" in readme.lower():
            violations.append("[integrity] README.md must not reference gtk3")
        if "gtk4" not in readme:
            violations.append("[integrity] README.md must document gtk4")
        if "gtk4-layer-shell" not in readme:
            violations.append("[integrity] README.md must document gtk4-layer-shell")

    for wf_name in ("dev.yml", "main.yml", "other.yml"):
        rel = f".github/workflows/{wf_name}"
        content = ctx.read_text(rel)
        if content is None:
            violations.append(f"[integrity] Missing CI workflow: {rel}")
            continue
        if "runs-on: ubuntu-26.04" not in content:
            violations.append(f"[integrity] {rel} must specify runs-on: ubuntu-26.04")
        if "runs-on: ubuntu-latest" in content:
            violations.append(f"[integrity] {rel} must not use runs-on: ubuntu-latest")
        if "archive.ubuntu.com/ubuntu/pool/universe/g/gtk4-layer-shell" in content:
            violations.append(f"[integrity] {rel} must not fetch legacy gtk4-layer-shell .deb")
        if "libgtk-4-dev libgtk4-layer-shell-dev" not in content:
            violations.append(f"[integrity] {rel} must install GTK4 dev packages")
        if r"azure\.archive\.ubuntu\.com" not in content or "archive.ubuntu.com" not in content:
            violations.append(f"[integrity] {rel} must bypass azure.archive.ubuntu.com mirror")
        if "Acquire::http::Timeout" not in content:
            violations.append(f"[integrity] {rel} must configure Acquire::http::Timeout")
        if "scripts/checks/run.py" not in content:
            violations.append(f"[integrity] {rel} must run scripts/checks/run.py")
        if "unittest discover -s scripts" not in content:
            violations.append(f"[integrity] {rel} must run the script tests")

    return violations
