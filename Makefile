# Common development tasks. `make help` lists them.
#
#   make check      needs only cargo and npm: lint, tests, drift checks, SDK, e2e
#   make check-all  check, the separately installed linters, msrv, test-tls and
#                   licenses: what ci.yml checks, except its static release build
#                   (CI also runs the SDK on two Node.js versions and zizmor's
#                   online audits)

CARGO ?= cargo
SDK_DIR := sdk/typescript
# The SDK's npm dependencies (Biome among them), installed by `npm ci` when
# package.json or package-lock.json is newer than this stamp. Every target
# that needs them depends on it, so `make -j` installs once, before them.
NODE_MODULES := $(SDK_DIR)/node_modules/.make-stamp
BIOME := $(SDK_DIR)/node_modules/.bin/biome
STATIC_TARGET := x86_64-unknown-linux-gnu
IMAGE ?= chibitempo:dev
VERSION := $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
# The oldest Rust that must compile chibitempo (`make msrv`).
MSRV := $(shell sed -n 's/^rust-version = "\(.*\)"/\1/p' Cargo.toml)
# GitHub Actions workflows.
WORKFLOWS := $(wildcard .github/workflows/*.yml)

# Tools that cargo and npm do not install (`make lint-all`, `make licenses`).
# CI cannot read these: its workflows name the same versions themselves (as
# action inputs, or as the release an action is pinned to), and so do the
# Dockerfile and release.yml for cargo-about. `make lint-versions`, which CI
# runs too, fails when they disagree and says what to bump.
CARGO_DENY_VERSION := 0.20.2
ACTIONLINT_VERSION := 1.7.12
ZIZMOR_VERSION := 1.30.1
HADOLINT_VERSION := 2.15.1
TYPOS_VERSION := 1.50.2
EDITORCONFIG_CHECKER_VERSION := 4.0.1
CARGO_ABOUT_VERSION := 0.9.2

# Recipe lines that run cargo builds start with `+`: under `make -j`, make
# then passes its jobserver on to cargo (which shares make's job slots instead
# of warning "failed to connect to jobserver"). Such lines also run under
# `make -n`.

# $(call tool,COMMAND,VERSION,HOW TO INSTALL): stops with the install hint when
# COMMAND is missing, and notes when its version is not the one CI uses.
tool = @command -v $(1) >/dev/null 2>&1 || { echo "$(1) is not installed (CI uses $(2)). $(3)" >&2; exit 1; }; \
	$(1) --version 2>&1 | grep -qF '$(2)' || echo "note: CI uses $(1) $(2), found: $$($(1) --version 2>&1 | head -n 1)" >&2

.PHONY: help build release static docker docker-run test test-tls test-scripts lint lint-rust lint-biome fmt \
	fmt-rust fmt-biome lint-deny lint-actions lint-docker lint-text lint-versions lint-all msrv licenses \
	openapi openapi-check \
	sdk sdk-build sdk-test e2e check check-all run clean

help: ## Show this help
	@grep -E '^[a-zA-Z0-9_-]+:.*?## ' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*?## "}; {printf "  %-14s %s\n", $$1, $$2}'

build: ## Debug build of the server
	+$(CARGO) build

release: ## Optimized build (target/release/chibitempo)
	+$(CARGO) build --release

static: ## Fully static binary (static glibc; runs on any x86_64 Linux)
	+RUSTFLAGS='-C target-feature=+crt-static' $(CARGO) build --release --target $(STATIC_TARGET)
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

test: ## Rust tests (default features)
	+$(CARGO) test

test-tls: ## Rust tests of the library and CLI with the tls feature (as released)
	+$(CARGO) test --features tls --lib --test cli

test-scripts: ## Tests of scripts/ and of the settings in deploy/ that the docs rely on (needs only sh)
	sh scripts/test-scripts.sh

# ---- Formatters and linters. `lint` and `fmt` need only cargo and npm. ----

lint: lint-rust lint-biome ## lint-rust, then lint-biome

lint-rust: ## rustfmt check, clippy (all targets and features; warnings are errors), rustdoc
	$(CARGO) fmt --all --check
	+$(CARGO) clippy --all-targets --all-features -- -D warnings
	+RUSTDOCFLAGS='-D warnings' $(CARGO) doc --no-deps --all-features --document-private-items

lint-biome: $(NODE_MODULES) ## Biome: format and lint check of the SDK, the Web UI and JSON files
	$(BIOME) ci --error-on-warnings

fmt: fmt-rust fmt-biome ## fmt-rust, then fmt-biome

fmt-rust: ## Format the Rust code (rustfmt)
	$(CARGO) fmt --all

fmt-biome: $(NODE_MODULES) ## Format the SDK and JSON files (Biome, with its safe fixes)
	$(BIOME) check --write

$(NODE_MODULES): $(SDK_DIR)/package.json $(SDK_DIR)/package-lock.json
	@command -v npm >/dev/null 2>&1 || { echo "npm is not installed: the SDK targets and Biome (one of the SDK's devDependencies) need Node.js 22 or later with npm." >&2; exit 1; }
	cd $(SDK_DIR) && npm ci
	@touch $@

lint-deny: ## Dependencies: licenses, advisories, duplicates, sources (cargo-deny)
	$(call tool,cargo-deny,$(CARGO_DENY_VERSION),Install it with: cargo install --locked cargo-deny@$(CARGO_DENY_VERSION))
	$(CARGO) deny check --hide-inclusion-graph

lint-actions: ## GitHub Actions workflows: actionlint (runs shellcheck) and zizmor (offline audits)
	$(call tool,actionlint,$(ACTIONLINT_VERSION),Install it with: go install github.com/rhysd/actionlint/cmd/actionlint@v$(ACTIONLINT_VERSION) (or brew install actionlint))
	$(call tool,zizmor,$(ZIZMOR_VERSION),Install it with: pipx install zizmor==$(ZIZMOR_VERSION) (or brew install zizmor))
	@command -v shellcheck >/dev/null 2>&1 || echo "note: shellcheck is not installed, so actionlint skips the run: scripts (CI checks them)" >&2
	actionlint $(WORKFLOWS)
	zizmor --offline --quiet $(WORKFLOWS) .github/dependabot.yml

lint-docker: ## Dockerfile (hadolint)
	$(call tool,hadolint,$(HADOLINT_VERSION),Install it with: brew install hadolint (or docker run --rm -i ghcr.io/hadolint/hadolint:v$(HADOLINT_VERSION) < Dockerfile))
	hadolint Dockerfile

lint-text: ## Spelling (typos), .editorconfig rules, the SDK's copy of LICENSE
	$(call tool,typos,$(TYPOS_VERSION),Install it with: rustup update stable && cargo +stable install --locked typos-cli@$(TYPOS_VERSION) (it needs a newer Rust than rust-toolchain.toml pins) or brew install typos-cli)
	$(call tool,editorconfig-checker,$(EDITORCONFIG_CHECKER_VERSION),Install it with: go install github.com/editorconfig-checker/editorconfig-checker/v4/cmd/editorconfig-checker@v$(EDITORCONFIG_CHECKER_VERSION) (or brew install editorconfig-checker))
	typos
	editorconfig-checker
	@cmp -s LICENSE $(SDK_DIR)/LICENSE || { echo "$(SDK_DIR)/LICENSE differs from LICENSE: copy it over" >&2; exit 1; }

lint-versions: ## The tool versions in the Makefile, workflows, Dockerfile and rust-toolchain.toml agree
	sh scripts/check-tool-versions.sh

lint-all: lint lint-deny lint-actions lint-docker lint-text lint-versions ## lint, lint-deny, lint-actions, lint-docker, lint-text, lint-versions

# As in CI, only whether it compiles: warnings are not turned into errors,
# since older compilers warn differently (e.g. unknown_lints for newer lints).
msrv: ## cargo check (all targets and features) with the oldest supported Rust (rust-version; uses rustup)
	rustup toolchain install $(MSRV) --profile minimal --no-self-update
	+RUSTUP_TOOLCHAIN=$(MSRV) $(CARGO) check --locked --all-targets --all-features

licenses: ## License notices of the release binary (cargo-about; glibc's files from Debian/Ubuntu) -> target/licenses/
	$(call tool,cargo-about,$(CARGO_ABOUT_VERSION),Install it with: cargo install --locked cargo-about@$(CARGO_ABOUT_VERSION) --features cli)
	@mkdir -p target/licenses
	sh scripts/third-party-licenses.sh target/licenses/THIRD_PARTY_LICENSES --features tls

# ---- OpenAPI document and TypeScript SDK ----

openapi: $(NODE_MODULES) ## Regenerate openapi.json and the TypeScript client (src/gen)
	+$(CARGO) run --quiet -- openapi -o openapi.json
	cd $(SDK_DIR) && npm run generate

# CI's two drift checks, generating into target/openapi-check: the working
# tree is left alone (uncommitted files that are up to date pass).
openapi-check: $(NODE_MODULES) ## openapi.json and src/gen are up to date (regenerated into target/ and compared)
	@rm -rf target/openapi-check && mkdir -p target/openapi-check
	+$(CARGO) run --locked --quiet -- openapi -o target/openapi-check/openapi.json
	@cmp -s openapi.json target/openapi-check/openapi.json || { echo "openapi.json is out of date: run make openapi" >&2; exit 1; }
	cd $(SDK_DIR) && node_modules/.bin/openapi-ts --silent --output $(CURDIR)/target/openapi-check/gen
	@diff -r $(SDK_DIR)/src/gen target/openapi-check/gen >/dev/null || { echo "$(SDK_DIR)/src/gen is out of date: run make openapi" >&2; exit 1; }

sdk: sdk-build ## Typecheck, lint (Biome) and build the TypeScript SDK
	cd $(SDK_DIR) && npm run typecheck && npm run lint

sdk-build: $(NODE_MODULES) ## Build the TypeScript SDK (dist/)
	cd $(SDK_DIR) && npm run build

sdk-test: $(NODE_MODULES) ## SDK unit tests and type tests
	cd $(SDK_DIR) && npm test

e2e: build sdk-build ## SDK end-to-end tests against the debug server binary
	cd $(SDK_DIR) && CHIBITEMPO_BIN=$(CURDIR)/target/debug/chibitempo node_modules/.bin/vitest run -c vitest.e2e.config.ts

# ---- All checks ----

check: lint test test-scripts openapi-check sdk sdk-test e2e ## Needs only cargo and npm: lint, test, test-scripts, openapi-check, sdk, sdk-test, e2e

check-all: check lint-all msrv test-tls licenses ## check, lint-all, msrv, test-tls, licenses: ci.yml's checks but the static build

run: ## Run a development server on 127.0.0.1:7777
	$(CARGO) run -- serve --db chibitempo.db

clean: ## Remove build outputs
	$(CARGO) clean
	rm -rf $(SDK_DIR)/dist
