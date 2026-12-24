# OS Detection
OS := $(shell uname -s)
ARCH := $(shell uname -m)

# Paths
PROJECT_DIR ?= $(patsubst %/,%,$(dir $(abspath $(lastword $(MAKEFILE_LIST)))))
CARGO_HOME ?= $(HOME)/.cargo
CARGO_BIN_DIR ?= $(CARGO_HOME)/bin

# Tool Commands
resolve_tool = $(or $(shell command -v $(1) 2>/dev/null),$(CARGO_BIN_DIR)/$(1))
RUSTUP ?= $(call resolve_tool,rustup)
CARGO ?= $(call resolve_tool,cargo)
CROSS ?= $(call resolve_tool,cross)
TRUNK ?= $(call resolve_tool,trunk)
WASM_BINDGEN ?= $(call resolve_tool,wasm-bindgen)
CARGO_SET_VERSION ?= $(call resolve_tool,cargo-set-version)
CARGO_MACHETE ?= $(call resolve_tool,cargo-machete)
MDBOOK ?= $(call resolve_tool,mdbook)
PINNED_NIGHTLY_TOOLCHAIN := nightly-2026-12-24
NIGHTLY_TOOLCHAIN ?= $(shell \
	if $(RUSTUP) toolchain list 2>/dev/null | grep -q '^$(PINNED_NIGHTLY_TOOLCHAIN)'; then \
		echo $(PINNED_NIGHTLY_TOOLCHAIN); \
	else \
		INSTALLED_NIGHTLY=$$($(RUSTUP) toolchain list 2>/dev/null | grep '^nightly' | head -n1 | cut -d' ' -f1 | sed -E 's/-(x86_64|aarch64|arm|i686|riscv64).*//'); \
		if [ -n "$$INSTALLED_NIGHTLY" ]; then echo "$$INSTALLED_NIGHTLY"; else echo nightly; fi; \
	fi)

# Explicitly force stable/nightly to avoid system-wide overrides
CARGO_STABLE     = $(CARGO) +stable
CARGO_NIGHTLY    = $(CARGO) +$(NIGHTLY_TOOLCHAIN)

# Colors for terminal output
AQUA  := \033[36m
RESET := \033[0m
BOLD  := \033[1m

.DEFAULT_GOAL := help

# Number of CPUs (portable): try GNU `nproc`, then POSIX `getconf`, then macOS `sysctl`
CPU_COUNT := $(shell nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 1)
CARGO_BUILD_JOBS := $(CPU_COUNT)

# Support positional argument for serve / run-be: make serve <settings_folder>
ifneq ($(filter $(firstword $(MAKECMDGOALS)),serve run-be),)
  SETTINGS_ARG := $(word 2,$(MAKECMDGOALS))
  ifneq ($(SETTINGS_ARG),)
    SETTINGS_FOLDER ?= $(SETTINGS_ARG)
    EXTRA_GOALS := $(wordlist 2,$(words $(MAKECMDGOALS)),$(MAKECMDGOALS))
    $(eval .PHONY: $(EXTRA_GOALS))
    $(eval $(EXTRA_GOALS):;@:)
  endif
endif
SETTINGS_FOLDER ?= $(settings_folder)
ifeq ($(SETTINGS_FOLDER),)
  SETTINGS_FOLDER := $(TULIPROX_HOME)
endif

.PHONY: help
help: ## Display this help
	@awk 'BEGIN {FS = ":.*##"; printf "\nUsage:\n  make $(AQUA)<target>$(RESET)\n"} /^[a-zA-Z_0-9-]+:.*?##/ { printf "  $(AQUA)%-26s$(RESET) %s\n", $$1, $$2 } /^##@/ { printf "\n$(BOLD)%s$(RESET)\n", substr($$0, 5) } ' $(MAKEFILE_LIST)

##@ Prerequisites:

.PHONY: install-tools
install-tools: rustup install-nightly-fmt cross trunk wasm-bindgen cargo-set-version cargo-machete mdbook markdownlint ## Install required development tools

.PHONY: install-nightly-fmt
install-nightly-fmt: ## Install nightly toolchain specifically for formatting and clippy
	@echo "📦 Ensuring nightly rustfmt and clippy are available"
	@$(RUSTUP) toolchain install $(PINNED_NIGHTLY_TOOLCHAIN) --component rustfmt --component clippy --profile minimal
	@echo "✅ Nightly rustfmt and clippy ready"

.PHONY: rustup
rustup: $(RUSTUP) ## Install Rust toolchain and cargo

$(RUSTUP):
	@echo "📦 Installing cargo"
	@curl -sL https://sh.rustup.rs | sh -s -- -y
	@echo "✅ Cargo installed"

.PHONY: cross
cross: $(CROSS) ## Install cross (multi-platform build tool)

$(CROSS):
	@echo "📦 Installing cross"
	@$(CARGO) install cross
	@echo "✅ Cross installed"

.PHONY: trunk
trunk: $(TRUNK) ## Install trunk (frontend build tool)

$(TRUNK):
	@echo "📦 Installing trunk"
	@$(CARGO) install trunk
	@echo "✅ Trunk installed"

.PHONY: wasm-bindgen
wasm-bindgen: $(WASM_BINDGEN) ## Install wasm-bindgen CLI (for frontend builds)

$(WASM_BINDGEN):
	@echo "📦 Installing wasm-bindgen CLI"
	@$(CARGO) install wasm-bindgen-cli
	@echo "✅ wasm-bindgen CLI installed"

.PHONY: cargo-set-version
cargo-set-version: $(CARGO_SET_VERSION) ## Install cargo-set-version (for version management)

$(CARGO_SET_VERSION):
	@echo "📦 Installing $@"
	@$(CARGO) install cargo-edit
	@echo "✅ $@ installed"

.PHONY: mdbook
mdbook: $(MDBOOK) ## Install mdBook (documentation generator)

$(MDBOOK):
	@echo "📦 Installing mdBook"
	@$(CARGO) install mdbook
	@echo "✅ mdBook installed"

.PHONY: cargo-machete
cargo-machete: $(CARGO_MACHETE) ## Install cargo-machete (unused dependency detector)

$(CARGO_MACHETE):
	@echo "📦 Installing $@"
	@$(CARGO) install cargo-machete
	@echo "✅ $@ installed"

.PHONY: markdownlint
markdownlint: ## Install markdownlint-cli2 (requires npm)
	@echo "📦 Installing markdownlint-cli2"
	@command -v npm >/dev/null 2>&1 || { \
		echo "❌ npm not found. Please install Node.js and npm first."; \
		exit 1; \
	}
	@npm install -g markdownlint-cli2
	@echo "✅ markdownlint-cli2 installed"

##@ Development:

.PHONY: verify validate ci
verify: ## Run format, clippy, markdown lint, tests, and trunk build (stops on error)
	@$(MAKE) fmt
	@$(MAKE) lint
	@$(MAKE) markdown-lint
	@$(MAKE) test
	@$(MAKE) trunk-build
	@$(MAKE) cargo-machete-check

validate: verify ## Alias for verify
ci: verify ## Alias for verify

.PHONY: trunk-build trunk-build-release
trunk-build: trunk ## Build the debug Web UI
	@echo "==> Building the Web UI (debug)"
	@cd frontend && NO_COLOR=true $(TRUNK) build

trunk-build-release: trunk ## Build the optimized Web UI
	@echo "==> Building the Web UI (release)"
	@wasm_tools_bin="$$(./bin/install_wasm_tools.sh 128)" && \
		cd frontend && PATH="$$wasm_tools_bin:$$PATH" NO_COLOR=true $(TRUNK) build --release

.PHONY: run-fe
run-fe: ## Run frontend development server with Trunk
	@echo "==> Serving frontend (trunk)"
	@cd frontend && $(TRUNK) serve

.PHONY: cargo-machete-check
cargo-machete-check: ## Detect unused dependencies across all crates (auto-installs cargo-machete if missing)
	@echo "==> Detecting unused dependencies"
	@command -v $(CARGO_MACHETE) >/dev/null 2>&1 || { \
		echo "📦 cargo-machete not found, installing..."; \
		$(CARGO) install cargo-machete; \
		echo "✅ cargo-machete installed"; \
	}
	@$(CARGO_MACHETE)

.PHONY: test
test: ## Run all workspace tests (Stable) — use detected CPU count for parallelism
	@echo "==> Running tests (stable) with $(CPU_COUNT) jobs/threads"
	@TMPDIR="$${TMPDIR:-/tmp}" RUST_TEST_THREADS=$(CPU_COUNT) ./bin/test.sh -j$(CPU_COUNT) --workspace -- --test-threads=$(CPU_COUNT)

.PHONY: test-slim
test-slim: ## Run all workspace tests with the dev-slim profile (Stable)
	@echo "==> Running tests (stable, dev-slim) with $(CPU_COUNT) jobs/threads"
	@TMPDIR="$${TMPDIR:-/tmp}" RUST_TEST_THREADS=$(CPU_COUNT) ./bin/test.sh --profile dev-slim -j$(CPU_COUNT) --workspace -- --test-threads=$(CPU_COUNT)

.PHONY: admission-test
admission-test: ## Verify admission, provider-slot, seek/reopen, shared-stream, and cleanup invariants
	@echo "==> Running HTTP admission and provider lifecycle tests"
	@$(CARGO_STABLE) test --package tuliprox api_utils::tests:: -- --test-threads=1
	@echo "==> Running client stream lifecycle tests"
	@$(CARGO_STABLE) test --package tuliprox api::model::streams::active_client_stream::tests:: -- --test-threads=1
	@echo "==> Running session, eviction, and provider-slot lifecycle tests"
	@$(CARGO_STABLE) test --package tuliprox-session -- --test-threads=1

.PHONY: testkit-test
testkit-test: ## Run unit tests in tuliprox-testkit
	@echo "==> Running testkit unit tests"
	@$(CARGO_STABLE) test --package tuliprox-testkit

.PHONY: testkit-e2e
testkit-e2e: plugins ## Run testkit E2E scenario suite against freshly built SUT (stages the bundled plugins first)
	@echo "==> Building tuliprox and tuliprox-testkit"
	@$(CARGO_STABLE) build --package tuliprox --package tuliprox-testkit
	@echo "==> Executing testkit scenario suite"
	@./bin/run-testkit-scenarios.sh

.PHONY: testkit-scenario
testkit-scenario: ## Run one testkit scenario: make testkit-scenario SCENARIO=<name> [RUN_ID=<id>]
	@if [ -z "$(SCENARIO)" ]; then \
		echo "❌ Error: SCENARIO is required."; \
		echo "Usage: make testkit-scenario SCENARIO=<scenario-name>"; \
		echo "Available scenarios:"; \
		ls test/fixtures/testkit/scenarios/*.yml | xargs -n1 basename | sed 's/\.yml$$//' | sed 's/^/  - /'; \
		exit 1; \
	fi
	@if [ ! -f "test/fixtures/testkit/scenarios/$(SCENARIO).yml" ]; then \
		echo "❌ Unknown scenario: $(SCENARIO)"; \
		exit 1; \
	fi
	@echo "==> Building tuliprox and tuliprox-testkit"
	@$(CARGO_STABLE) build --package tuliprox --package tuliprox-testkit
	@mkdir -p testkit-report/$(SCENARIO)
	@echo "==> Running scenario $(SCENARIO)"
	@TULIPROX_TESTKIT_SUT_BINARY="$(PROJECT_DIR)/target/debug/tuliprox" \
		./target/debug/tuliprox-testkit controller \
		--scenario test/fixtures/testkit/scenarios/$(SCENARIO).yml \
		--report-directory testkit-report/$(SCENARIO) \
		$(if $(RUN_ID),--run-id $(RUN_ID),)
	@echo "==> Report: testkit-report/$(SCENARIO)/summary.txt"

.PHONY: plugin-sdk-version
plugin-sdk-version: ## Set the plugin API/SDK/macros version (VERSION=x.y.z) and refresh every plugin Cargo.lock
	@test -n "$(VERSION)" || { echo "usage: make plugin-sdk-version VERSION=x.y.z" >&2; exit 2; }
	@./bin/plugin-sdk-version.sh "$(VERSION)"

.PHONY: plugin-ui-css
plugin-ui-css: ## Compile frontend/scss/plugin_ui.scss into the committed plugin_ui.css (via the comparison test)
	@echo "==> Compiling plugin UI styles"
	@UPDATE_PLUGIN_UI_CSS=1 $(CARGO_STABLE) test -p tuliprox --bin tuliprox -- plugin_ui_css_matches_the_compiled_scss

.PHONY: plugin-fixtures
plugin-fixtures: ## Build the wasm plugin test fixtures (wasm32-wasip2) into target/plugin-fixtures
	@echo "==> Building plugin test fixtures (wasm32-wasip2)"
	@./bin/build_plugin_fixture.sh
	@echo "✅ Plugin fixtures written to target/plugin-fixtures/plugins"

PLUGIN_EXAMPLES := sports-enricher hf-epg-matcher matrix-notifier discord-notifier slack-notifier gotify-notifier \
	ntfy-notifier pushover-notifier rest-notifier telegram-notifier command-notifier

.PHONY: plugin-examples
plugin-examples: ## Build + package the example plugins and the rendered template (wasm32-wasip2) into target/plugin-examples
	@echo "==> Building example plugins (wasm32-wasip2)"
	@for example in $(PLUGIN_EXAMPLES); do ./bin/package-plugin.sh plugins/examples/$$example || exit 1; done
	@echo "==> Rendering and building the plugin template"
	@rm -rf target/plugin-examples/template
	@./bin/new-plugin.sh my-plugin target/plugin-examples/template/my-plugin
	@./bin/package-plugin.sh target/plugin-examples/template/my-plugin
	@echo "✅ Example plugins written to target/plugin-examples/*.tlpx"

# The input plugins that live in this repository, under plugins/inputs/<id>.
INPUT_PLUGINS := youtube-input

.PHONY: plugin-inputs
plugin-inputs: ## Build + package every input plugin (wasm32-wasip2) into target/plugin-<id>/<id>.tlpx
	@echo "==> Building the input plugins (wasm32-wasip2): $(INPUT_PLUGINS)"
	@for id in $(INPUT_PLUGINS); do \
		mkdir -p target/plugin-$$id; \
		./bin/package-plugin.sh plugins/inputs/$$id --out target/plugin-$$id/$$id.tlpx || exit 1; \
	done
	@echo "✅ Input plugins written to target/plugin-<id>/<id>.tlpx"

# The integration plugins that live in this repository, under plugins/integrations/<id>.
INTEGRATION_PLUGINS := matchday

.PHONY: plugin-integrations
plugin-integrations: ## Build + package every integration plugin (wasm32-wasip2) into target/plugin-<id>/<id>.tlpx
	@echo "==> Building the integration plugins (wasm32-wasip2): $(INTEGRATION_PLUGINS)"
	@for id in $(INTEGRATION_PLUGINS); do \
		mkdir -p target/plugin-$$id; \
		./bin/package-plugin.sh plugins/integrations/$$id --out target/plugin-$$id/$$id.tlpx || exit 1; \
	done
	@echo "✅ Integration plugins written to target/plugin-<id>/<id>.tlpx"

.PHONY: plugin-youtube-input
plugin-youtube-input: ## Build + package the youtube-input plugin (wasm32-wasip2) into target/plugin-youtube-input
	@echo "==> Building youtube-input (wasm32-wasip2)"
	@mkdir -p target/plugin-youtube-input
	@./bin/package-plugin.sh plugins/inputs/youtube-input --out target/plugin-youtube-input/youtube-input.tlpx
	@echo "✅ youtube-input written to target/plugin-youtube-input/youtube-input.tlpx"

.PHONY: plugins
plugins: plugin-inputs plugin-integrations ## Build + stage every bundled plugin into target/staged-plugins/<id>/
	@echo "==> Staging bundled plugins into target/staged-plugins"
	@rm -rf target/staged-plugins
	@mkdir -p target/staged-plugins
	@for id in $(INPUT_PLUGINS) $(INTEGRATION_PLUGINS); do \
		mkdir -p target/staged-plugins/$$id; \
		unzip -qo target/plugin-$$id/$$id.tlpx -d target/staged-plugins/$$id || exit 1; \
	done
	@echo "✅ Bundled plugins staged into target/staged-plugins"

.PHONY: build build-release
build: target/debug/tuliprox trunk-build ## Build the debug backend binary and Web UI

build-release: target/release/tuliprox trunk-build-release ## Build the release backend binary and Web UI

# Let Cargo track Rust source and dependency changes even when the binary exists.
.PHONY: FORCE
FORCE:

target/debug/tuliprox target/release/tuliprox: target/%/tuliprox: FORCE
	@echo "==> Building tuliprox ($*) with $(CARGO_BUILD_JOBS) jobs"
	@TMPDIR="$${TMPDIR:-/tmp}" $(CARGO_STABLE) build $(if $(filter release,$*),--release) -j$(CARGO_BUILD_JOBS) --package tuliprox

.PHONY: serve run-be
serve: ## Run tuliprox server with settings folder: make serve <settings_folder>
	@if [ -z "$(SETTINGS_FOLDER)" ]; then \
		echo "❌ Error: Settings folder is required."; \
		echo "Usage: make serve <settings_folder>  OR  make serve SETTINGS_FOLDER=<settings_folder>"; \
		exit 1; \
	fi
	@echo "==> Starting tuliprox server with TULIPROX_HOME=$(SETTINGS_FOLDER)"
	TULIPROX_HOME="$(SETTINGS_FOLDER)" $(CARGO) run --manifest-path $(PROJECT_DIR)/Cargo.toml --package tuliprox --bin tuliprox -- -s

.PHONY: serve-fe
serve-fe: ## Run frontend dev server with Trunk: make serve-fe
	@echo "==> Starting frontend dev server (trunk serve)"
	@cd $(PROJECT_DIR)/frontend && $(TRUNK) serve --address 127.0.0.1

run-be: serve ## Alias for serve

.PHONY: architecture-check
architecture-check: ## Verify workspace dependency direction and Docker crate lists
	@echo "==> Checking the architecture gate itself"
	./bin/check-workspace-deps-test.sh
	@echo "==> Checking workspace dependency direction"
	./bin/check-workspace-deps.sh
	@echo "==> Checking Docker skeleton crate lists"
	./bin/check-docker-crates.sh
	@echo "==> Checking the plugin SDK version"
	./bin/plugin-sdk-version.sh --check

.PHONY: i18n-check
i18n-check: ## Report every locale whose keys drift from en.json
	@echo "==> Checking locale keys"
	./bin/check-i18n.sh

.PHONY: pre-merge-check
pre-merge-check: ## Verify a merged tree: architecture, clippy, locale keys, workspace tests
	@$(MAKE) --no-print-directory architecture-check lint i18n-check test

.PHONY: doctor-check
doctor-check: ## Verify the DVR doctor still matches the routes it reports on
	@echo "==> Checking bin/dvr_doctor.sh"
	./bin/dvr_doctor-test.sh

.PHONY: lint
lint: ## Run clippy linter (Nightly)
	@echo "==> Running clippy (nightly)"
	$(CARGO_NIGHTLY) clippy --workspace --all-targets -- -D warnings

.PHONY: lint-fix
lint-fix: ## Automatically fix clippy suggestions (Nightly)
	@echo "==> Applying clippy auto-fixes"
	$(CARGO_NIGHTLY) clippy --fix --workspace --allow-dirty --allow-staged -- -D clippy::uninlined_format_args

.PHONY: fmt
fmt: ## Format all code using nightly rules (Compact)
	@echo "==> Formatting code (nightly)"
	$(CARGO_NIGHTLY) fmt --all
	@$(MAKE) --no-print-directory plugin-fmt

.PHONY: plugin-fmt
plugin-fmt: ## Format all plugin crates using nightly rules
	@for d in plugins/inputs/* plugins/integrations/* plugins/examples/*-notifier; do \
		if [ -d "$$d" ] && [ -f "$$d/Cargo.toml" ]; then \
			$(CARGO_NIGHTLY) fmt --manifest-path "$$d/Cargo.toml"; \
		fi; \
	done

.PHONY: fmt-check
fmt-check: ## Check if code follows formatting rules (Nightly)
	@echo "==> Checking formatting (nightly)"
	$(CARGO_NIGHTLY) fmt --all -- --check
	@$(MAKE) --no-print-directory plugin-fmt-check
	@echo "==> Checking git diff for whitespace errors"
	git diff --check

.PHONY: plugin-fmt-check
plugin-fmt-check: ## Check formatting on all plugin crates
	@for d in plugins/inputs/* plugins/integrations/* plugins/examples/*-notifier; do \
		if [ -d "$$d" ] && [ -f "$$d/Cargo.toml" ]; then \
			$(CARGO_NIGHTLY) fmt --manifest-path "$$d/Cargo.toml" -- --check || exit 1; \
		fi; \
	done

.PHONY: markdown-lint mdlint
markdown-lint: ## Lint markdown files
	@echo "==> Linting markdown files"
# 	@command -v markdownlint-cli2 >/dev/null 2>&1 || { \
# 		echo "❌ markdownlint-cli2 not found. Install with: npm install -g markdownlint-cli2"; \
# 		exit 1; \
# 	}
	@# Installed markdownlint-cli2 (PATH or bun global bin) first, npx as fallback; paths stay in shell variables.
	@ml="$$(command -v markdownlint-cli2 2>/dev/null)"; \
	if [ -z "$$ml" ] && [ -x "$$HOME/.bun/bin/markdownlint-cli2" ]; then ml="$$HOME/.bun/bin/markdownlint-cli2"; fi; \
	set -- "docs/src/**/*.md" "README.md" "CHANGELOG.md" "CONTRIBUTING.md" "docker/README.md"; \
	if [ -n "$$ml" ]; then "$$ml" "$$@"; else npx markdownlint-cli2 "$$@"; fi
	@echo "✅ Markdown linting complete"

mdlint: markdown-lint ## Alias for markdown-lint

.PHONY: docs
docs: mdbook ## Build static documentation into frontend/build/docs
	@echo "==> Building documentation"
	@$(MDBOOK) build
	@echo "✅ Documentation built at frontend/build/docs"

.PHONY: docs-serve
docs-serve: mdbook ## Serve documentation locally with mdBook
	@echo "==> Serving documentation"
	@$(MDBOOK) serve --open

.PHONY: docs-clean
docs-clean: ## Remove generated documentation output
	@echo "==> Removing generated documentation"
	@rm -rf frontend/build/docs
	@echo "✅ Documentation output removed"

.PHONY: web-dist
web-dist: mdbook trunk ## Build static documentation and frontend assets
	@echo "==> Building web assets"
	@./bin/build_fe.sh release
	@echo "✅ Web assets built"
