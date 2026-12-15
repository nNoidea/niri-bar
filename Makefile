.PHONY: all build install uninstall test guard check clean boxtest

all: build

build:
	cargo build --release

install:
	cargo install --path . --locked
	-pkill -x niri-bar 2>/dev/null || true
	@sleep 0.15
	-niri msg action spawn -- niri-bar 2>/dev/null || true

uninstall:
	cargo uninstall niri-bar

# Repo-wide programmatic guardrails (auto-discovers scripts/checks/check_*.py & test_*.py)
guard:
	@python3 -B ./scripts/checks/run.py

# Full verification suite: repo guards + script unit tests + fmt + clippy + cargo tests
test:
	@printf "\n\033[1;36m━━ 1/3 Repository Guards ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\033[0m\n"
	@python3 -B ./scripts/checks/run.py
	@printf "\n\033[1;36m━━ 2/3 Script Unit Tests ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\033[0m\n"
	@python3 -B -m unittest discover -s scripts -p "test_*.py"
	@printf "\n\033[1;36m━━ 3/3 Rust Verification (fmt · clippy · tests) ━━━━━━━━━━━━━━━\033[0m\n"
	@cargo fmt --all -- --check
	@cargo check --all-targets
	@cargo clippy --all-targets --all-features --locked -- -D warnings
	@cargo test --all-targets --all-features --locked
	@printf "\n\033[1;32m✓ All quality gates passed.\033[0m\n"

boxtest:
	./scripts/boxtest.sh

check:
	cargo check --all-targets

clean:
	cargo clean
