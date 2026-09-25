# Common development tasks. `make help` lists them.

CARGO ?= cargo
SDK_DIR := sdk/typescript
MUSL_TARGET := x86_64-unknown-linux-musl

.PHONY: help build release static test lint fmt openapi sdk sdk-test e2e check run clean

help: ## Show this help
	@grep -E '^[a-zA-Z0-9_-]+:.*?## ' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*?## "}; {printf "  %-10s %s\n", $$1, $$2}'

build: ## Debug build of the server
	$(CARGO) build

release: ## Optimized build (target/release/chibitempo)
	$(CARGO) build --release

static: ## Fully static musl build (needs musl-tools and `rustup target add x86_64-unknown-linux-musl`)
	@! command -v rustup >/dev/null || rustup target list --installed | grep -qx '$(MUSL_TARGET)' || { echo "missing Rust target: run 'rustup target add $(MUSL_TARGET)'" >&2; exit 1; }
	$(CARGO) build --release --target $(MUSL_TARGET)
	@ls -l target/$(MUSL_TARGET)/release/chibitempo

test: ## Rust tests
	$(CARGO) test

lint: ## rustfmt check + clippy
	$(CARGO) fmt --all --check
	$(CARGO) clippy --all-targets -- -D warnings

fmt: ## Format Rust code
	$(CARGO) fmt --all

openapi: ## Regenerate openapi.json and the TypeScript client
	$(CARGO) run --quiet -- openapi -o openapi.json
	cd $(SDK_DIR) && npm run generate

sdk: ## Install, typecheck, lint and build the TypeScript SDK
	cd $(SDK_DIR) && npm ci && npm run typecheck && npm run lint && npm run build

sdk-test: ## SDK unit tests
	cd $(SDK_DIR) && npm test

e2e: build ## SDK end-to-end tests against the debug server binary
	cd $(SDK_DIR) && CHIBITEMPO_BIN=$(CURDIR)/target/debug/chibitempo npm run test:e2e

check: lint test sdk sdk-test e2e ## Everything CI runs

run: ## Run a development server on 127.0.0.1:7777
	$(CARGO) run -- serve --db chibitempo.db

clean: ## Remove build outputs
	$(CARGO) clean
	rm -rf $(SDK_DIR)/dist
