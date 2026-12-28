# Common development tasks. `make help` lists them.
#
#   make check      needs only Blood (with clang), Python 3 and npm: lint,
#                   tests, drift checks, SDK, e2e
#   make check-all  check, the other linters, the static build and licenses:
#                   what ci.yml checks (CI also runs the SDK on two Node.js
#                   versions, make verify and online audits)
#
# `nix develop` gives a shell with everything they need (flake.nix).

# The compiler; package.blood names its version (`make blood` installs it).
BLOOD ?= $(shell command -v blood 2>/dev/null || echo $(HOME)/.blood/bin/blood)
# What Blood compiles C and links with: clang, with a cache for SQLite.
BLOOD_CC ?= $(CURDIR)/scripts/cc.sh
export BLOOD_CC
BUILD := build
BIN := $(BUILD)/chibitempo
SDK_DIR := sdk/typescript
# The SDK's npm dependencies (Biome among them), installed by `npm ci` when
# package.json or package-lock.json is newer than this stamp. Every target
# that needs them depends on it, so `make -j` installs once, before them.
NODE_MODULES := $(SDK_DIR)/node_modules/.make-stamp
BIOME := $(SDK_DIR)/node_modules/.bin/biome
STATIC_BIN := $(BUILD)/static/chibitempo
IMAGE ?= chibitempo:dev
VERSION := $(shell sed -n 's/^ *version: "\(.*\)"/\1/p' package.blood | head -n 1)
# What the binary is built from.
SOURCES := package.blood package.lock $(shell find src vendor -type f)
# GitHub Actions workflows.
WORKFLOWS := $(wildcard .github/workflows/*.yml)

# $(call tool,COMMAND): stops with a hint when COMMAND is missing.
tool = @command -v $(1) >/dev/null 2>&1 || { echo "$(1) is not installed. nix develop has it, at the version that CI uses (flake.nix)." >&2; exit 1; }

.PHONY: help blood build static docker docker-run test verify test-scripts lint lint-blood lint-biome fmt \
	lint-actions lint-docker lint-nix lint-text lint-versions lint-all licenses \
	embed embed-check openapi openapi-check \
	sdk sdk-build sdk-test blood-sdk-test e2e check check-all run clean

help: ## Show this help
	@grep -E '^[a-zA-Z0-9_-]+:.*?## ' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*?## "}; {printf "  %-14s %s\n", $$1, $$2}'

blood: ## Install the Blood release that package.blood names into ~/.blood (checked against scripts/blood.sha256)
	sh scripts/install-blood.sh

build: $(BIN) ## Optimized build of the server (build/chibitempo)

$(BIN): $(SOURCES)
	@mkdir -p $(@D)
	$(BLOOD) build -o $@

static: $(STATIC_BIN) ## Fully static binary (glibc; runs on any Linux with this CPU architecture) -> build/static/chibitempo
	@ls -l $(STATIC_BIN)

# BLOOD_CPU: Blood's default needs a CPU with AVX2.
$(STATIC_BIN): $(SOURCES) scripts/static-cc.sh scripts/cc.sh
	@mkdir -p $(@D)
	BLOOD_CPU=generic BLOOD_CC=$(CURDIR)/scripts/static-cc.sh $(BLOOD) build -o $@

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

# Many tests drive the binary: they start servers and run commands.
test: $(BIN) ## Tests of the server, the CLI and the MCP server
	CHIBITEMPO_BIN=$(CURDIR)/$(BIN) BLOOD='$(BLOOD)' sh scripts/test.sh

verify: $(NODE_MODULES) ## Recovery proofs, model-based engine tests and SDK properties (Linux, Lean 4)
	cd verification && npm ci --ignore-scripts
	BLOOD='$(BLOOD)' python3 verification/verify.py
	cd $(SDK_DIR) && npm test -- test/unit/recovery.test.ts

test-scripts: ## Tests of scripts/ and of the settings in deploy/ that the docs rely on (needs only sh)
	sh scripts/test-scripts.sh

# ---- Formatters and linters. `lint` and `fmt` need no further tools. ----

lint: lint-blood embed-check lint-biome ## lint-blood, embed-check, then lint-biome

lint-blood: ## Blood: type and ownership check, lint (any finding is an error; blood-lint.json)
	$(BLOOD) check
	$(BLOOD) lint

lint-biome: $(NODE_MODULES) ## Biome: format and lint check of the SDK, the Web UI and JSON files
	$(BIOME) ci --error-on-warnings

fmt: $(NODE_MODULES) ## Format the SDK and JSON files (Biome, with its safe fixes; Blood has no formatter yet)
	$(BIOME) check --write

$(NODE_MODULES): $(SDK_DIR)/package.json $(SDK_DIR)/package-lock.json
	@command -v npm >/dev/null 2>&1 || { echo "npm is not installed: the SDK targets and Biome (one of the SDK's devDependencies) need Node.js 22 or later with npm." >&2; exit 1; }
	cd $(SDK_DIR) && npm ci
	@touch $@

lint-actions: ## GitHub Actions workflows: actionlint (runs shellcheck) and zizmor (offline audits; all of them with GH_TOKEN)
	$(call tool,actionlint)
	$(call tool,zizmor)
	@command -v shellcheck >/dev/null 2>&1 || echo "note: shellcheck is not installed, so actionlint skips the run: scripts (CI checks them)" >&2
	actionlint $(WORKFLOWS)
	zizmor $(if $(GH_TOKEN)$(GITHUB_TOKEN),,--offline) --quiet $(WORKFLOWS) $(wildcard .github/actions/*/action.yml) .github/dependabot.yml

lint-nix: ## flake.nix (nixfmt)
	$(call tool,nixfmt)
	nixfmt --check flake.nix

lint-docker: ## Dockerfile (hadolint)
	$(call tool,hadolint)
	hadolint Dockerfile

lint-text: ## Spelling (typos), .editorconfig rules, the SDK's copy of LICENSE
	$(call tool,typos)
	$(call tool,editorconfig-checker)
	typos
	editorconfig-checker
	@cmp -s LICENSE $(SDK_DIR)/LICENSE || { echo "$(SDK_DIR)/LICENSE differs from LICENSE: copy it over" >&2; exit 1; }

lint-versions: ## Check the Blood toolchain and chibitempo release versions
	sh scripts/check-tool-versions.sh
	python3 scripts/sync-version.py --check

lint-all: lint lint-actions lint-docker lint-nix lint-text lint-versions ## lint, lint-actions, lint-docker, lint-nix, lint-text, lint-versions

licenses: ## License notices of the static binary (on Debian or Ubuntu) -> build/licenses/
	@mkdir -p $(BUILD)/licenses
	BLOOD='$(BLOOD)' sh scripts/third-party-licenses.sh $(BUILD)/licenses/THIRD_PARTY_LICENSES

# ---- Embedded files, OpenAPI document and TypeScript SDK ----

# src/embedded/ holds what the binary carries: the dashboard, openapi.json,
# the CLI guide, the skill and the time zone database.
embed: ## Write ui/, openapi.json, the guide and the skill into src/embedded/
	python3 scripts/embed.py

embed-check: ## src/embedded/ is up to date
	python3 scripts/embed.py --check

openapi: embed $(NODE_MODULES) ## After an edit of openapi.json: embed it and regenerate the TypeScript client (src/gen)
	cd $(SDK_DIR) && npm run generate

# Generates into build/openapi-check: the working tree is left alone.
openapi-check: embed-check $(NODE_MODULES) ## The embedded openapi.json and src/gen are up to date
	@rm -rf $(BUILD)/openapi-check && mkdir -p $(BUILD)/openapi-check
	cd $(SDK_DIR) && node_modules/.bin/openapi-ts --silent --output $(CURDIR)/$(BUILD)/openapi-check/gen
	@diff -r $(SDK_DIR)/src/gen $(BUILD)/openapi-check/gen >/dev/null || { echo "$(SDK_DIR)/src/gen is out of date: run make openapi" >&2; exit 1; }

sdk: sdk-build ## Typecheck, lint (Biome) and build the TypeScript SDK
	cd $(SDK_DIR) && npm run typecheck && npm run lint

sdk-build: $(NODE_MODULES) ## Build the TypeScript SDK (dist/)
	cd $(SDK_DIR) && npm run build

blood-sdk-test: $(BIN) ## Test the standalone Blood SDK and its Git consumer against an isolated server
	cd sdk/blood && $(BLOOD) pkg fetch && $(BLOOD) check && $(BLOOD) lint && $(BLOOD) test
	BLOOD='$(BLOOD)' python3 scripts/test-blood-sdk.py --binary $(BIN)

sdk-test: $(NODE_MODULES) ## SDK unit tests and type tests
	cd $(SDK_DIR) && npm test

e2e: $(BIN) sdk-build ## SDK end-to-end tests against the server binary
	cd $(SDK_DIR) && CHIBITEMPO_BIN=$(CURDIR)/$(BIN) node_modules/.bin/vitest run -c vitest.e2e.config.ts

# ---- All checks ----

check: lint test test-scripts openapi-check sdk sdk-test blood-sdk-test e2e ## Server, OpenAPI and both SDKs

check-all: check lint-all static licenses ## check, lint-all, static, licenses (run verify separately)

run: $(BIN) ## Run a development server on 127.0.0.1:7777
	$(BIN) serve --db chibitempo.db

clean: ## Remove build outputs
	rm -rf $(BUILD) $(SDK_DIR)/dist
