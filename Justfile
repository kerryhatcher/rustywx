# rustywx — just commands for local development and CI parity
#
# Usage:
#   just          # run all checks (same as CI)
#   just fmt      # format code
#   just lint     # run clippy
#   just test     # run all tests
#   just ci       # run full CI suite locally

default: ci

# ── Formatting ──────────────────────────────────────────────────
fmt:
    cargo fmt --all -- --check

fmt-fix:
    cargo fmt --all

# ── Linting ─────────────────────────────────────────────────────
lint:
    cargo clippy --locked --all-targets --all-features -- -D warnings

lint-fix:
    cargo clippy --locked --all-targets --all-features --fix --allow-dirty --allow-staged

# ── Compilation ─────────────────────────────────────────────────
check:
    cargo check --locked --all-targets --all-features

# ── Testing ─────────────────────────────────────────────────────
test:
    cargo test --locked --all-features

test-doc:
    cargo test --locked --doc

msrv:
    cargo +$(cargo metadata --locked --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "rustywx") | .rust_version') test --locked --release --all-features

# ── Security ────────────────────────────────────────────────────
# deny.toml holds the only advisory exception list (owner, UTC review-by,
# category). The wrapper judges `cargo audit` against it and fails closed.
# CI and the scheduled scan run these same recipes' commands.
# Pinned tools (same pins as ci.yml and supply-chain.yml): cargo-audit 0.22.2,
# cargo-deny 0.20.2, cargo-vet 0.10.4, python3 >= 3.11 (tomllib) and the one
# Python dependency, hash-pinned PyYAML 6.0.3 (scripts/requirements.txt).
# `just supply-chain-tools` checks them. If PyYAML is missing, run
# `just supply-chain-venv` and export SUPPLY_CHAIN_PYTHON=target/supply-chain-venv/bin/python
py := env_var_or_default("SUPPLY_CHAIN_PYTHON", "python3")

supply-chain-venv:
    python3 -m venv target/supply-chain-venv
    target/supply-chain-venv/bin/python -m pip install --disable-pip-version-check --quiet --require-hashes -r scripts/requirements.txt
    @echo "export SUPPLY_CHAIN_PYTHON=$PWD/target/supply-chain-venv/bin/python"

supply-chain-tools:
    {{quote(py)}} -I scripts/advisory_policy.py tools
    {{quote(py)}} -I scripts/vet_policy.py tools

audit:
    {{quote(py)}} -I scripts/advisory_policy.py audit

audit-offline:
    {{quote(py)}} -I scripts/advisory_policy.py audit -- --no-fetch --stale

deny:
    {{quote(py)}} -I scripts/advisory_policy.py deny
    {{quote(py)}} -I scripts/check_target_deps.py

# cargo-vet: exemption policy (owner, UTC review-by, ceiling), then `cargo vet --locked`.
vet:
    {{quote(py)}} -I scripts/vet_policy.py run

supply-chain-test:
    {{quote(py)}} -I -m unittest discover -s scripts/tests

# ── Secrets detection ───────────────────────────────────────────
gitleaks:
    gitleaks detect --source . --verbose

# ── Vulnerability scanning ───────────────────────────────────────
trivy:
    trivy filesystem --scanners vuln,secret,misconfig --severity HIGH,CRITICAL --exit-code 1 .

# ── Spell checking ──────────────────────────────────────────────
typos:
    typos --config typos.toml

# ── Link checking ───────────────────────────────────────────────
lychee:
    lychee --no-progress --exclude 'localhost|127\.0\.0\.1|crates\.io' .

# ── Secrets scan (kingfisher) ───────────────────────────────────
kingfisher:
    kingfisher scan --exclude target --exclude .git --exclude Cargo.lock .

# ── Pre-commit ──────────────────────────────────────────────────
pre-commit:
    pre-commit run --all-files

pre-commit-install:
    pre-commit install
    pre-commit install --hook-type pre-push

# ── Full CI suite (all checks in order) ─────────────────────────
ci: fmt lint check test audit deny vet supply-chain-test gitleaks typos
    @echo ""
    @echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
    @echo "  All CI checks passed ✓"
    @echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"

# ── Full CI suite including slow checks ─────────────────────────
ci-full: ci test-doc trivy lychee kingfisher
    @echo ""
    @echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
    @echo "  Full CI suite passed ✓"
    @echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"

# ── Build ───────────────────────────────────────────────────────
build:
    cargo build --locked --release

# ── Run (release build) ─────────────────────────────────────────
run:
    cd app && cargo run --locked --release

# ── Native Wayland smoke test ──────────────────────────────────
wayland-smoke: build
    scripts/wayland-smoke.sh target/release/rustywx

# ── Clean ───────────────────────────────────────────────────────
clean:
    cargo clean

# ── Setup (install all required tools) ──────────────────────────
setup:
    rustup component add clippy rustfmt
    cargo install cargo-audit cargo-deny just typos-cli lychee
    pip install pre-commit
    pre-commit install
    pre-commit install --hook-type pre-push
    @echo "Run 'just setup-tools' to install external scanners"

setup-tools:
    @echo "Install these tools manually:"
    @echo "  gitleaks:  https://github.com/gitleaks/gitleaks#installing"
    @echo "           or use Docker: source ~/.zshrc.d/gitleaks.zsh"
    @echo "  trivy:     https://trivy.dev/latest/getting-started/installation/"
    @echo "  shellcheck: apt install shellcheck"
