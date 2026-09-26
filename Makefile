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

# Linters that cargo and npm do not install (`make lint-all`), at the versions
# CI uses (deploy/github-workflows/ci.yml): bump both together.
CARGO_DENY_VERSION := 0.20.2

# $(call tool,COMMAND,VERSION,HOW TO INSTALL): stops with the install hint when
# COMMAND is missing, and notes when its version is not the one CI uses.
tool = @command -v $(1) >/dev/null 2>&1 || { echo "$(1) is not installed (CI uses $(2)). $(3)" >&2; exit 1; }; \
	$(1) --version 2>&1 | grep -qF '$(2)' || echo "note: CI uses $(1) $(2), found: $$($(1) --version 2>&1 | head -n 1)" >&2

.PHONY: help build release static docker docker-run test lint lint-biome lint-deny msrv fmt openapi sdk sdk-test e2e check run clean

help: ## Show this help
	@grep -E '^[a-zA-Z0-9_-]+:.*?## ' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*?## "}; {printf "  %-10s %s\n", $$1, $$2}'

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

lint: lint-biome ## rustfmt, clippy and rustdoc (all features) and Biome: needs only cargo and npm
	$(CARGO) fmt --all --check
	$(CARGO) clippy --all-targets --all-features -- -D warnings
	RUSTDOCFLAGS='-D warnings' $(CARGO) doc --no-deps --all-features --document-private-items

lint-biome: $(BIOME) ## Biome: format and lint check of the SDK, the Web UI and JSON files
	$(BIOME) ci --error-on-warnings

$(BIOME):
	@command -v npm >/dev/null 2>&1 || { echo "npm is not installed: Biome comes with the SDK's devDependencies (Node.js 22 or later)." >&2; exit 1; }
	cd $(SDK_DIR) && npm ci

lint-deny: ## Dependencies: licenses, advisories, duplicates, sources (cargo-deny)
	$(call tool,cargo-deny,$(CARGO_DENY_VERSION),Install it with: cargo install --locked cargo-deny@$(CARGO_DENY_VERSION))
	$(CARGO) deny check --hide-inclusion-graph

msrv: ## Check with the minimum supported Rust (rust-version in Cargo.toml; uses rustup)
	rustup toolchain install $(MSRV) --profile minimal --no-self-update
	RUSTUP_TOOLCHAIN=$(MSRV) $(CARGO) check --all-targets --all-features

fmt: $(BIOME) ## Format Rust (rustfmt), the SDK and JSON files (Biome, with its safe fixes)
	$(CARGO) fmt --all
	$(BIOME) check --write

openapi: ## Regenerate openapi.json and the TypeScript client
	$(CARGO) run --quiet -- openapi -o openapi.json
	cd $(SDK_DIR) && npm run generate

sdk: ## Install, typecheck, lint and build the TypeScript SDK
	cd $(SDK_DIR) && npm ci && npm run typecheck && npm run lint && npm run build

sdk-test: ## SDK unit tests
	cd $(SDK_DIR) && npm test

e2e: build ## SDK end-to-end tests against the debug server binary
	cd $(SDK_DIR) && CHIBITEMPO_BIN=$(CURDIR)/target/debug/chibitempo npm run test:e2e

check: lint lint-deny msrv test sdk sdk-test e2e ## Everything CI runs

run: ## Run a development server on 127.0.0.1:7777
	$(CARGO) run -- serve --db chibitempo.db

clean: ## Remove build outputs
	$(CARGO) clean
	rm -rf $(SDK_DIR)/dist
