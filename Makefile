# Common development tasks. `make help` lists them.

CARGO ?= cargo
SDK_DIR := sdk/typescript
# Biome is one of the SDK's devDependencies (`npm ci` installs it).
BIOME := $(SDK_DIR)/node_modules/.bin/biome
STATIC_TARGET := x86_64-unknown-linux-gnu
IMAGE ?= chibitempo:dev
VERSION := $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
# The oldest Rust that must compile chibitempo (`make msrv`).
MSRV := $(shell sed -n 's/^rust-version = "\(.*\)"/\1/p' Cargo.toml)
# GitHub Actions workflows (before and after moving them to .github/workflows).
WORKFLOWS := $(wildcard .github/workflows/*.yml deploy/github-workflows/*.yml)

# Linters that cargo and npm do not install (`make lint-all`), at the versions
# CI uses (deploy/github-workflows/ci.yml): bump both together.
CARGO_DENY_VERSION := 0.20.2
ACTIONLINT_VERSION := 1.7.12
ZIZMOR_VERSION := 1.30.1
HADOLINT_VERSION := 2.15.1
TYPOS_VERSION := 1.50.3
EDITORCONFIG_CHECKER_VERSION := 4.0.2
# Collects the license notices of the crates in the binary (`make licenses`).
CARGO_ABOUT_VERSION := 0.9.2

# $(call tool,COMMAND,VERSION,HOW TO INSTALL): stops with the install hint when
# COMMAND is missing, and notes when its version is not the one CI uses.
tool = @command -v $(1) >/dev/null 2>&1 || { echo "$(1) is not installed (CI uses $(2)). $(3)" >&2; exit 1; }; \
	$(1) --version 2>&1 | grep -qF '$(2)' || echo "note: CI uses $(1) $(2), found: $$($(1) --version 2>&1 | head -n 1)" >&2

.PHONY: help build release static docker docker-run test test-tls lint lint-biome fmt \
	lint-deny lint-actions lint-docker lint-text lint-all msrv licenses openapi sdk sdk-test e2e check run clean

help: ## Show this help
	@grep -E '^[a-zA-Z0-9_-]+:.*?## ' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*?## "}; {printf "  %-12s %s\n", $$1, $$2}'

build: ## Debug build of the server
	$(CARGO) build

release: ## Optimized build (target/release/chibitempo)
	$(CARGO) build --release

static: ## Fully static binary (static glibc; runs on any x86_64 Linux)
	RUSTFLAGS='-C target-feature=+crt-static' $(CARGO) build --release --target $(STATIC_TARGET)
	@ls -l target/$(STATIC_TARGET)/release/chibitempo

docker: ## Build the Docker image (IMAGE=chibitempo:dev)
	docker build \
	  --build-arg VERSION=$(VERSION) \
	  --build-arg REVISION=$$(git rev-parse HEAD 2>/dev/null || echo unknown) \
	  --build-arg CREATED=$$(date -u +%Y-%m-%dT%H:%M:%SZ) \
	  -t $(IMAGE) .

docker-run: ## Run the image hardened on 127.0.0.1:7777 (needs CHIBITEMPO_AUTH_TOKEN)
	@test -n "$$CHIBITEMPO_AUTH_TOKEN" || { echo "set CHIBITEMPO_AUTH_TOKEN" >&2; exit 1; }
	docker run --rm -it --name chibitempo \
	  --read-only --cap-drop ALL --security-opt no-new-privileges \
	  -p 127.0.0.1:7777:7777 -v chibitempo:/data \
	  -e CHIBITEMPO_AUTH_TOKEN $(IMAGE)

test: ## Rust tests
	$(CARGO) test

test-tls: ## Rust tests of the library and CLI with the tls feature (as released)
	$(CARGO) test --features tls --lib --test cli

# ---- Formatters and linters. `lint` and `fmt` need only cargo and npm. ----

lint: lint-biome ## rustfmt, clippy, rustdoc (all features) and Biome
	$(CARGO) fmt --all --check
	$(CARGO) clippy --all-targets --all-features -- -D warnings
	RUSTDOCFLAGS='-D warnings' $(CARGO) doc --no-deps --all-features --document-private-items

lint-biome: $(BIOME) ## Biome: format and lint check of the SDK, the Web UI and JSON files
	$(BIOME) ci --error-on-warnings

$(BIOME):
	@command -v npm >/dev/null 2>&1 || { echo "npm is not installed: Biome comes with the SDK's devDependencies (Node.js 22 or later)." >&2; exit 1; }
	cd $(SDK_DIR) && npm ci

fmt: $(BIOME) ## Format Rust (rustfmt), the SDK and JSON files (Biome, with its safe fixes)
	$(CARGO) fmt --all
	$(BIOME) check --write

lint-deny: ## Dependencies: licenses, advisories, duplicates, sources (cargo-deny)
	$(call tool,cargo-deny,$(CARGO_DENY_VERSION),Install it with: cargo install --locked cargo-deny@$(CARGO_DENY_VERSION))
	$(CARGO) deny check --hide-inclusion-graph

lint-actions: ## GitHub Actions workflows: actionlint (runs shellcheck) and zizmor
	$(call tool,actionlint,$(ACTIONLINT_VERSION),Install it with: go install github.com/rhysd/actionlint/cmd/actionlint@v$(ACTIONLINT_VERSION) (or brew install actionlint))
	$(call tool,zizmor,$(ZIZMOR_VERSION),Install it with: pipx install zizmor==$(ZIZMOR_VERSION) (or brew install zizmor))
	@command -v shellcheck >/dev/null 2>&1 || echo "note: shellcheck is not installed, so actionlint skips the run: scripts (CI checks them)" >&2
	actionlint $(WORKFLOWS)
	zizmor --offline --quiet $(WORKFLOWS) .github/dependabot.yml

lint-docker: ## Dockerfile (hadolint)
	$(call tool,hadolint,$(HADOLINT_VERSION),Install it with: brew install hadolint (or docker run --rm -i ghcr.io/hadolint/hadolint:v$(HADOLINT_VERSION) < Dockerfile))
	hadolint Dockerfile

lint-text: ## Spelling (typos), .editorconfig rules, the SDK's copy of LICENSE
	$(call tool,typos,$(TYPOS_VERSION),Install it with: cargo install --locked typos-cli@$(TYPOS_VERSION))
	$(call tool,editorconfig-checker,$(EDITORCONFIG_CHECKER_VERSION),Install it with: go install github.com/editorconfig-checker/editorconfig-checker/v4/cmd/editorconfig-checker@v$(EDITORCONFIG_CHECKER_VERSION) (or brew install editorconfig-checker))
	typos
	editorconfig-checker
	@cmp -s LICENSE $(SDK_DIR)/LICENSE || { echo "$(SDK_DIR)/LICENSE differs from LICENSE: copy it over" >&2; exit 1; }

lint-all: lint lint-deny lint-actions lint-docker lint-text ## Every linter, including the separately installed ones

msrv: ## Check with the minimum supported Rust (rust-version in Cargo.toml; uses rustup)
	rustup toolchain install $(MSRV) --profile minimal --no-self-update
	RUSTUP_TOOLCHAIN=$(MSRV) $(CARGO) check --all-targets --all-features

licenses: ## License notices of the crates in the release binary (cargo-about) -> target/THIRD_PARTY_LICENSES
	$(call tool,cargo-about,$(CARGO_ABOUT_VERSION),Install it with: cargo install --locked cargo-about@$(CARGO_ABOUT_VERSION) --features cli)
	@mkdir -p target
	scripts/third-party-licenses.sh target/THIRD_PARTY_LICENSES --features tls

# ---- OpenAPI document and TypeScript SDK ----

openapi: ## Regenerate openapi.json and the TypeScript client
	$(CARGO) run --quiet -- openapi -o openapi.json
	cd $(SDK_DIR) && npm run generate

sdk: ## Install, typecheck, lint and build the TypeScript SDK
	cd $(SDK_DIR) && npm ci && npm run typecheck && npm run lint && npm run build

sdk-test: ## SDK unit tests
	cd $(SDK_DIR) && npm test

e2e: build ## SDK end-to-end tests against the debug server binary
	cd $(SDK_DIR) && CHIBITEMPO_BIN=$(CURDIR)/target/debug/chibitempo npm run test:e2e

check: lint-all msrv test test-tls sdk sdk-test e2e ## Everything CI runs

run: ## Run a development server on 127.0.0.1:7777
	$(CARGO) run -- serve --db chibitempo.db

clean: ## Remove build outputs
	$(CARGO) clean
	rm -rf $(SDK_DIR)/dist
