# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# banlieue — Kubernetes-native abstract virtualization API.
#
# This Makefile is the single source of workflow truth for both local
# development and CI. Conventions follow the 5-spot project pattern:
#
#   - All workflow logic lives here, not in workflow YAML.
#   - Docker images are built from pre-built Linux binaries (cross-compiled
#     via `cross` or a native toolchain) — never `cargo build` inside the
#     container.
#   - One Dockerfile + one Dockerfile.chainguard, parameterised by BINARY.
#
# Local dev loop (the "ideal" from CLAUDE.md):
#
#   make kind-up                                # create cluster + apply CRDs
#   cargo run -p banlieue -- controller         # run controller out-of-cluster
#
# Full in-cluster loop (needed for the vSphere provider once 1B lands):
#
#   make kind-create                            # create the cluster
#   make crds                                   # generate deploy/crds/
#   make kind-deploy-crds                       # apply CRDs
#   make kind-load                              # build the single banlieue image
#   make kind-deploy-controller                 # apply controller manifests

.DEFAULT_GOAL := help

# ----- Variables ------------------------------------------------------------

# Workspace layout. A single binary now packages every role; the controller
# and each provider are subcommands (`banlieue controller`, `banlieue provider
# vsphere`). See ADR-0004.
WORKSPACE_BINARIES := banlieue

# Default binary for docker-build / kind-load when not specified.
BINARY ?= banlieue

# Image configuration
REGISTRY     ?= ghcr.io
ORG          ?= firestoned
IMAGE_TAG    ?= latest-dev
NAMESPACE    ?= banlieue-system

# Target architecture for the generic `docker-image` build (amd64 | arm64).
ARCH         ?= amd64
# Fully-qualified image reference the generic build tags. ORG is optional — set
# `ORG=` (empty) for registries that host the image at the repo root
# (e.g. `<registry>/banlieue:<tag>`), which is what `banlieue bootstrap
# --registry <registry>` expects.
IMAGE_REF    ?= $(REGISTRY)$(if $(strip $(ORG)),/$(ORG),)/$(BINARY):$(IMAGE_TAG)
# Same as IMAGE_REF, minus the tag -- used to print the real pushed digest
# as a `name@sha256:...` reference (see docker-image below).
IMAGE_NAME   ?= $(REGISTRY)$(if $(strip $(ORG)),/$(ORG),)/$(BINARY)

# Base image overrides. EMPTY by default so the digest-pinned `pinned-base`
# stage in each Dockerfile wins and `make docker-*` builds exactly what CI
# builds. These previously defaulted to *floating tags* and were passed
# unconditionally as --build-arg, which silently overrode the Dockerfiles'
# digest pins on every build — reproducible in the file, not in practice.
#
# Set one only to build against something else — an air-gapped mirror or the
# Chainguard FIPS variant:
#   make docker-build-amd64 BASE_IMAGE=<mirror>/distroless/cc-debian13:nonroot
#   make docker-build-chainguard CHAINGUARD_BASE_IMAGE=cgr.dev/chainguard/glibc-dynamic:latest-fips
# An override deliberately bypasses the digest pin.
BASE_IMAGE            ?=
CHAINGUARD_BASE_IMAGE ?=

# Expand to a --build-arg only when an override is actually set; otherwise the
# Dockerfile default (the digest-pinned `pinned-base` stage) is used. Passing
# BASE_IMAGE="" would override that default with the empty string and break
# `FROM ${BASE_IMAGE}`.
BASE_IMAGE_BUILD_ARG = $(if $(strip $(BASE_IMAGE)),--build-arg BASE_IMAGE="$(BASE_IMAGE)",) --build-arg BASE_IMAGE_REF="$(BASE_IMAGE_REF)"
CHAINGUARD_BASE_IMAGE_BUILD_ARG = $(if $(strip $(CHAINGUARD_BASE_IMAGE)),--build-arg BASE_IMAGE="$(CHAINGUARD_BASE_IMAGE)",) --build-arg BASE_IMAGE_REF="$(CHAINGUARD_BASE_IMAGE_REF)"

# What each build actually used, for org.opencontainers.image.base.name: the
# override when set, otherwise the pinned `FROM` read out of the matching
# Dockerfile. So an air-gapped build labels itself with the mirror it really
# pulled from, not with an upstream registry it never contacted.
BASE_IMAGE_REF = $(if $(strip $(BASE_IMAGE)),$(BASE_IMAGE),$(shell awk '$$1 == "FROM" { print $$2; exit }' Dockerfile))
CHAINGUARD_BASE_IMAGE_REF = $(if $(strip $(CHAINGUARD_BASE_IMAGE)),$(CHAINGUARD_BASE_IMAGE),$(shell awk '$$1 == "FROM" { print $$2; exit }' Dockerfile.chainguard))

# Version information
VERSION ?= $(shell git describe --tags --always --dirty 2>/dev/null || echo "dev")
GIT_SHA ?= $(shell git rev-parse HEAD 2>/dev/null || echo "unknown")

# Container tool (docker or podman)
CONTAINER_TOOL ?= docker

# Supply chain (SBOM / VEX / scanning). Versions pinned; CI uses the same.
VEXCTL_VERSION ?= 0.4.1
GRYPE_VERSION  ?= 0.118.0
PRODUCT_PURL   ?= pkg:oci/banlieue
# The pre-lay image's Grype gate (ADR-0113, amendment: a gate for the pre-lay
# image). PRELAY_IMAGE_REF is the image to scan, by digest; the gate fails on
# a finding at or above PRELAY_GRYPE_FAIL_ON that Debian has already fixed.
PRELAY_IMAGE_REF     ?=
PRELAY_GRYPE_FAIL_ON ?= high
PRELAY_VEX_DIR       ?= .vex/prelay
PRELAY_GRYPE_SARIF   ?= grype-prelay.sarif
# Inputs for the local auto-vex mirrors (`make vex-auto-*`).
GRYPE_JSON         ?= grype.json
AFFECTED_FUNCTIONS ?= .vex/.affected-functions.json
RELEASE_BINARY     ?= target/release/banlieue
SBOM_FILES         ?= $(wildcard target/release/*.cdx.json docker-sbom-*.json)

# Kind configuration
KIND_VERSION       ?= 0.24.0
KIND_CLUSTER_NAME  ?= banlieue-dev
KIND_NODE_IMAGE    ?= kindest/node:v1.31.0
KIND_IMAGE          = $(REGISTRY)/$(ORG)/$(BINARY):local-dev

# CRD output
CRD_OUT_DIR ?= deploy/crds

# Generated CRD API reference (rendered by the docs site)
API_DOCS_OUT ?= docs/src/reference/api.md

# Logging for the *-run-local targets. `?=` yields to a RUST_LOG passed in the
# environment, so a CLI override wins, e.g. `RUST_LOG=debug,kube=debug make run-local`.
# RUST_LOG_VSPHERE derives from RUST_LOG so the same override flows to the
# provider, while quieting the noisy vim_rs dependency by default; override it
# directly to control vim_rs verbosity.
RUST_LOG          ?= info,kube=warn
RUST_LOG_VSPHERE  ?= $(RUST_LOG),vim_rs=warn

# CALM (FINOS Common Architecture Language Model) configuration
CALM_CLI_VERSION  ?= 1.37.0
CALM_ARCH          := docs/architecture/calm/architecture.json
CALM_TEMPLATES     := docs/architecture/calm/templates/mermaid
CALM_DIAGRAMS_OUT  := docs/src/architecture

# ----- Help -----------------------------------------------------------------

help: ## Show this help
	@echo 'Usage: make [target] [VAR=value ...]'
	@echo ''
	@echo 'Available targets:'
	@awk 'BEGIN {FS = ":.*## "} /^[a-zA-Z0-9_.-]+:.*## / {printf "  %-32s %s\n", $$1, $$2}' $(MAKEFILE_LIST)
	@echo ''
	@echo 'Common variables:'
	@echo '  BINARY=<crate-bin>             (default: $(BINARY))'
	@echo '  KIND_CLUSTER_NAME=<name>       (default: $(KIND_CLUSTER_NAME))'
	@echo '  IMAGE_TAG=<tag>                (default: $(IMAGE_TAG))'

.PHONY: help install build build-debug build-linux-amd64 build-linux-arm64 \
        prepare-binaries-linux-amd64 prepare-binaries-linux-arm64 \
        test test-lib lint format clean crds api-docs run-local \
        kind-apiserver-check kind-apiserver-check-apply \
        ci-code-changed \
        provider-vsphere-run-local imagebuilder-run-local \
        docker-build docker-build-amd64 docker-build-arm64 \
        docker-build-chainguard docker-buildx docker-buildx-chainguard docker-push \
        sbom vexctl-install vex-validate vex-assemble \
        grype-install grype-prelay \
        vex-auto-presence vex-auto-reachability \
        kind-install kind-create kind-delete kind-load \
        kind-deploy-crds kind-deploy-controller kind-up kind-down kind-status \
        kind-deploy-provider-vsphere kind-deploy-operator kind-kubeconfig \
        kind-bootstrap-install kind-e2e-install kind-e2e kind-e2e-ci kind-e2e-logs \
        kind-e2e-bootstrap kind-e2e-dry-run kind-e2e-escape-hatch \
        kind-e2e-workload kind-e2e-pause kind-e2e-workload-namespace kind-e2e-class \
        clusterctl-components clusterctl-install clusterctl-local-repo \
        release-manifests install-yaml crds-yaml admission-policies-yaml network-policies-yaml \
        kind-capi-create kind-capi-delete kind-capi-init kind-e2e-capi kind-e2e-capi-logs \
        kind-e2e-capi-bootstrap kind-e2e-capi-bootstrap-run \
        claim-live-test claim-policy-live-test move-fields-policy-live-test provider-ref-policy-live-test credentialsref-policy-live-test address-live-test pool-claim-e2e vsphere-pool-claim-e2e azure-pool-claim-e2e azure-sealing-isolation-e2e ch-e2e ch-gpu-e2e ch-vtpm-e2e ch-deferred-e2e ch-restart-e2e ch-host-install-test ch-polkit-test hostca-policy-test ektrustbundle-policy-test azure-governance-policy-test azure-custom-data-policy-test ec2-governance-policy-test ec2-attestation-keys-policy-test enclave-measurements-policy-test ec2-hosts-finalizer-policy-test lambda-microvms-policy-test lambda-microvms-e2e lambda-microvms-pool-e2e lambda-microvms-orphan-e2e lambda-microvms-live-test lambda-microvms-context-zip ec2-e2e ec2-mac-e2e ec2-pool-e2e ec2-sealed-pool-e2e ec2-orphan-e2e ec2-sealing-isolation-e2e ec2-e2e-all ec2-enclave-e2e ec2-enclave-pool-e2e ec2-enclave-refusal-e2e ec2-enclave-stopped-e2e ec2-enclave-lifecycle-e2e provider-connection-policy-test provider-bench ch-pool-timings \
        dev-oidc-up dev-oidc-attach dev-oidc-github-creds dev-oidc-login \
        dev-oidc-try-claim dev-oidc-status dev-oidc-down \
        dev-oidc-k0s-up dev-oidc-k0s-login dev-oidc-k0s-grant \
        dev-oidc-k0s-status dev-oidc-k0s-down \
        vcsim-up vcsim-down vcsim-logs \
        docs docs-serve docs-clean docs-deploy \
        calm-diagrams calm-docify calm-validate \
        k0s-all k0s-vms k0s-config k0s-apply k0s-kubeconfig k0s-join k0s-script-test k0s-destroy k0s-clean \
        k0s-sync k0s-remote-all k0s-remote-vms k0s-remote-config k0s-remote-apply \
        k0s-remote-kubeconfig k0s-remote-destroy k0s-fetch-kubeconfig \
        debian-image debian-image-clean debian-image-sync debian-image-remote \
        debian-image-clean-remote

# ----- Development ----------------------------------------------------------

install: ## Ensure Rust toolchain is installed
	@rustup --version 2>/dev/null || { echo "Install Rust from https://rustup.rs"; exit 1; }
	@echo "✓ rustup: $$(rustup --version)"

build: ## Build all workspace crates (release, native platform)
	cargo build --release --all

build-debug: ## Build all workspace crates (debug)
	cargo build --all

test: ## Run all workspace tests
	cargo test --all

test-lib: ## Run library tests only
	cargo test --all --lib

lint: ## Check formatting and run clippy with -D warnings
	cargo fmt --all -- --check
	cargo clippy --all-targets --all-features -- -D warnings

format: ## Format all crates
	cargo fmt --all

clean: ## Clean build artefacts
	cargo clean

# ----- CI gating ------------------------------------------------------------
#
# These paths decide whether a pull request runs the Rust build, test and image
# jobs. They were `build.yaml`'s workflow-level `paths:` filter until roadmap 16
# #1 — a workflow-level filter cannot coexist with a required aggregator check,
# because a workflow that never triggers reports no contexts at all and the PR
# blocks on a context that is pending forever. The filter therefore moved here
# and is applied per job instead.
#
# Keep this in sync with the `changes` job in .github/workflows/build.yaml.
CI_CODE_PATHS_RE ?= ^(crates/|Cargo\.toml$$|Cargo\.lock$$|Dockerfile|\.dockerignore$$|scripts/prelay-kairos-raw\.sh$$|\.github/workflows/build\.yaml$$|\.github/actions/|\.vex/)

ci-code-changed: ## Print true/false: does the diff against BASE_REF touch build-relevant paths? (CI gating, roadmap 16 #1)
	@base="$${BASE_REF:-origin/main}"; \
	if ! git rev-parse --verify --quiet "$$base" >/dev/null; then \
	  echo "true"; \
	  exit 0; \
	fi; \
	if ! changed="$$(git diff --name-only "$$base...HEAD" 2>/dev/null)"; then \
	  echo "true"; \
	  exit 0; \
	fi; \
	if printf '%s\n' "$$changed" | grep -Eq '$(CI_CODE_PATHS_RE)'; then \
	  echo "true"; \
	else \
	  echo "false"; \
	fi

# ----- CALM (architecture-as-code, FINOS) -----------------------------------

calm-validate: ## Validate the CALM architecture against the meta-schema
	@command -v npx >/dev/null 2>&1 || { echo "Error: npx not found. Install Node.js from https://nodejs.org"; exit 1; }
	@npx --yes @finos/calm-cli@$(CALM_CLI_VERSION) validate \
	  -a $(CALM_ARCH) \
	  -f pretty

calm-docify: ## Generate a documentation site from the CALM model (alias of template with docify subcommand)
	@command -v npx >/dev/null 2>&1 || { echo "Error: npx not found. Install Node.js from https://nodejs.org"; exit 1; }
	@echo "Docifying CALM architecture via @finos/calm-cli@$(CALM_CLI_VERSION)..."
	@mkdir -p $(CALM_DIAGRAMS_OUT)
	@rm -f $(CALM_DIAGRAMS_OUT)/system.md $(CALM_DIAGRAMS_OUT)/flows.md $(CALM_DIAGRAMS_OUT)/*.hbs
	@npx --yes @finos/calm-cli@$(CALM_CLI_VERSION) docify \
	  -a $(CALM_ARCH) \
	  -d $(CALM_TEMPLATES) \
	  -o $(CALM_DIAGRAMS_OUT)
	@for f in $(CALM_DIAGRAMS_OUT)/*.hbs; do \
	  [ -e "$$f" ] || continue; \
	  mv "$$f" "$${f%.hbs}"; \
	done
	@echo "✓ CALM docify output written to $(CALM_DIAGRAMS_OUT)/"

calm-diagrams: ## Render CALM Mermaid diagrams into $(CALM_DIAGRAMS_OUT)
	@if [ "$(SKIP_CALM_DIAGRAMS)" = "1" ]; then \
	  echo "SKIP_CALM_DIAGRAMS=1 — using existing files in $(CALM_DIAGRAMS_OUT)"; \
	  for f in flows.md system.md; do \
	    test -f $(CALM_DIAGRAMS_OUT)/$$f || { echo "Error: $(CALM_DIAGRAMS_OUT)/$$f missing"; exit 1; }; \
	  done; \
	else \
	  command -v npx >/dev/null 2>&1 || { echo "Error: npx not found. Install Node.js from https://nodejs.org"; exit 1; }; \
	  echo "Rendering CALM diagrams via @finos/calm-cli@$(CALM_CLI_VERSION)..."; \
	  mkdir -p $(CALM_DIAGRAMS_OUT); \
	  rm -f $(CALM_DIAGRAMS_OUT)/system.md $(CALM_DIAGRAMS_OUT)/flows.md $(CALM_DIAGRAMS_OUT)/*.hbs; \
	  npx --yes @finos/calm-cli@$(CALM_CLI_VERSION) template \
	    -a $(CALM_ARCH) \
	    -d $(CALM_TEMPLATES) \
	    -o $(CALM_DIAGRAMS_OUT); \
	  echo "Stripping .hbs suffix from rendered files..."; \
	  for f in $(CALM_DIAGRAMS_OUT)/*.hbs; do \
	    [ -e "$$f" ] || continue; \
	    mv "$$f" "$${f%.hbs}"; \
	  done; \
	  echo "✓ CALM diagrams written to $(CALM_DIAGRAMS_OUT)/"; \
	fi

# ----- Release changelog (git-cliff) ----------------------------------------
#
# CHANGELOG.md is the user-facing release changelog, generated from
# Conventional Commits by cliff.toml (roadmap 12 §4.8). Regenerate it before
# tagging, with TAG naming the release about to be cut so its entries move out
# of "Unreleased". release-notes renders a single release for the GitHub
# Release body. A prerelease tag (vX.Y.Z-rc.N) never matches cliff.toml's
# tag_pattern, so its notes need TAG set to it: they then cover everything
# since the last stable release. CI does this for every prerelease.

GIT_CLIFF ?= git-cliff
RELEASE_NOTES ?= notes/RELEASE_NOTES.md
# Pinned git-cliff release for CI, verified against its published SHA-512
# (Scorecard Pinned-Dependencies: no unhashed download).
GIT_CLIFF_VERSION ?= 2.14.2
GIT_CLIFF_SHA512 ?= 26d1f7c8ea2400f2ccb0b2e7f321635f600b583bf4cd1f7afaa5e8c24068ad1088a2504e0a4d9f4333d4bb20a80329327d9462634343ee3af91e1a7fbdc6f18a
GIT_CLIFF_INSTALL_DIR ?= $(HOME)/.local/bin

changelog: ## Regenerate CHANGELOG.md from the commit history (TAG=vX.Y.Z to name the release being cut)
	@command -v $(GIT_CLIFF) >/dev/null 2>&1 || { echo "Error: git-cliff not found. Install: https://git-cliff.org/docs/installation"; exit 1; }
	@$(GIT_CLIFF) --config cliff.toml $(if $(TAG),--tag $(TAG)) --output CHANGELOG.md
	@echo "✓ CHANGELOG.md regenerated"

release-notes: ## Render one release's notes into $(RELEASE_NOTES): the tag HEAD is on, or TAG=vX.Y.Z to preview an untagged release
	@command -v $(GIT_CLIFF) >/dev/null 2>&1 || { echo "Error: git-cliff not found. Install: https://git-cliff.org/docs/installation"; exit 1; }
	@mkdir -p $(dir $(RELEASE_NOTES))
	@$(GIT_CLIFF) --config cliff.toml $(if $(TAG),--tag $(TAG) --unreleased,--current) --strip header --output $(RELEASE_NOTES)
	@echo "✓ Release notes written to $(RELEASE_NOTES)"

# ----- Engineering log rollover ---------------------------------------------
#
# .claude/CHANGELOG.md is the internal engineering log (not the git-cliff
# CHANGELOG.md above). Once it holds CHANGELOG_ROLLOVER_ENTRIES entries it moves,
# unchanged, to .claude/changelog/<date>.md and a new log starts. Run before
# prepending an entry; below the limit it does nothing.

CHANGELOG_ROLLOVER_ENTRIES ?= 50

changelog-rollover: ## Archive .claude/CHANGELOG.md to .claude/changelog/<date>.md once it holds CHANGELOG_ROLLOVER_ENTRIES (50) entries
	@CHANGELOG_ROLLOVER_ENTRIES=$(CHANGELOG_ROLLOVER_ENTRIES) scripts/changelog-rollover.sh

changelog-rollover-test: ## Test scripts/changelog-rollover.sh in a throwaway directory
	@scripts/changelog-rollover-test.sh

DCO_RANGE ?= origin/main..HEAD

dco-check: ## Fail unless every commit in DCO_RANGE (default origin/main..HEAD) is signed off by its author
	@scripts/dco-check.sh $(DCO_RANGE)

dco-check-test: ## Test scripts/dco-check.sh against throwaway repositories
	@scripts/dco-check-test.sh

cancel-merged-pr-runs: ## Cancel the unfinished pull_request runs of a just-merged PR (HEAD_REF, HEAD_REPO, SELF_RUN_ID, GITHUB_REPOSITORY, GH_TOKEN)
	@scripts/cancel-merged-pr-runs.sh

cancel-merged-pr-runs-test: ## Test scripts/cancel-merged-pr-runs.sh against a fake gh
	@scripts/cancel-merged-pr-runs-test.sh

check-infra-identifiers: ## Fail if a tracked file names real infrastructure (generic patterns; plus ~/.config/banlieue/infra-denylist when present)
	@scripts/check-infra-identifiers.sh

check-infra-identifiers-test: ## Test scripts/check-infra-identifiers.sh against throwaway repositories
	@scripts/check-infra-identifiers-test.sh

azure-roles-check: ## Check deploy/provider-azure/ roles: runtime/ holds nothing a cloud team controls and its base role = union of the assigned roles; setup/ holds no runtime write (ADR-0159 Decision 3)
	@scripts/check-azure-roles.sh

azure-roles-check-test: ## Test scripts/check-azure-roles.sh against broken copies of the roles (needs jq)
	@scripts/check-azure-roles-test.sh

ec2-iam-check: ## Check deploy/provider-ec2/iam/: templates parse with known placeholders; runtime/ grants only on what banlieue creates, bootstrap/ only on what the site pre-creates; each covered by its base (ADR-0174)
	@scripts/render-ec2-iam.sh --check

ec2-iam-check-test: ## Test scripts/render-ec2-iam.sh against broken copies of deploy/provider-ec2/iam/ (needs jq)
	@scripts/render-ec2-iam-test.sh

ec2-iam-render: ## Fill deploy/provider-ec2/iam/ with a site's values (ACCOUNT_ID, REGION, ... from the environment) into EC2_IAM_OUT outside the repo; EC2_IAM_FILES picks files
	@test -n "$(EC2_IAM_OUT)" || { echo "set EC2_IAM_OUT=<dir outside the repository>" >&2; exit 2; }
	@scripts/render-ec2-iam.sh "$(EC2_IAM_OUT)" $(EC2_IAM_FILES)

lambda-microvms-iam-check: ## Check deploy/provider-lambda-microvms/iam/: templates parse with known placeholders; runtime/bootstrap split by owner, each covered by its base; no MicroVM token granted; resource shapes as IAM defines them; source binding and revocation in shape
	@scripts/render-lambda-microvms-iam.sh --check

lambda-microvms-iam-check-test: ## Test scripts/render-lambda-microvms-iam.sh against broken copies of deploy/provider-lambda-microvms/iam/ (needs jq)
	@scripts/render-lambda-microvms-iam-test.sh

lambda-microvms-iam-render: ## Fill deploy/provider-lambda-microvms/iam/ with a site's values (ACCOUNT_ID, REGION, PROVIDER_NAME, ..., EXTRA_TAG_KEYS from the environment) into LAMBDA_MICROVMS_IAM_OUT outside the repo; LAMBDA_MICROVMS_IAM_FILES picks files
	@test -n "$(LAMBDA_MICROVMS_IAM_OUT)" || { echo "set LAMBDA_MICROVMS_IAM_OUT=<dir outside the repository>" >&2; exit 2; }
	@scripts/render-lambda-microvms-iam.sh "$(LAMBDA_MICROVMS_IAM_OUT)" $(LAMBDA_MICROVMS_IAM_FILES)

build-el8: ## Build the banlieue binary against glibc 2.28 for RHEL 8 hosts, in an el8 container -> target/el8/banlieue (the release job runs this; EL8_IMAGE / EL8_PROXY / EL8_CA_FILE / EL8_JOBS; container runtime needs >= 12 GiB)
	@scripts/build-el8.sh

build-el8-test: ## Test scripts/build-el8.sh and the release wiring of the el8 asset in build.yaml (pure checks; starts no container; needs yq)
	@scripts/build-el8-test.sh

ch-storage-to-xfs-test: ## Test scripts/ch-storage-to-xfs.sh (pure checks; sudo CH_XFS_LIVE=1 adds the whole move on a loop device)
	@scripts/ch-storage-to-xfs-test.sh

ch-storage-swap-to-xfs-test: ## Test scripts/ch-storage-swap-to-xfs.sh (pure checks; sudo CH_XFS_LIVE=1 adds the whole move with a loop device as swap)
	@scripts/ch-storage-swap-to-xfs-test.sh

git-cliff-install: ## Install the pinned git-cliff (linux/amd64) into $(GIT_CLIFF_INSTALL_DIR), SHA-512 verified
	@set -eu; tmp=$$(mktemp -d); trap 'rm -rf "$$tmp"' EXIT; \
	  f=git-cliff-$(GIT_CLIFF_VERSION)-x86_64-unknown-linux-gnu.tar.gz; \
	  curl -fsSL -o "$$tmp/$$f" https://github.com/orhun/git-cliff/releases/download/v$(GIT_CLIFF_VERSION)/$$f; \
	  echo "$(GIT_CLIFF_SHA512)  $$tmp/$$f" | sha512sum -c - >/dev/null; \
	  tar -xzf "$$tmp/$$f" -C "$$tmp"; \
	  mkdir -p $(GIT_CLIFF_INSTALL_DIR); install -m 0755 "$$tmp/git-cliff-$(GIT_CLIFF_VERSION)/git-cliff" $(GIT_CLIFF_INSTALL_DIR)/git-cliff
	@echo "✓ git-cliff $(GIT_CLIFF_VERSION) installed in $(GIT_CLIFF_INSTALL_DIR)"

# ----- Documentation (MkDocs Material) --------------------------------------

docs: api-docs calm-diagrams ## Build the MkDocs site into docs/site/ (regenerates the API reference + CALM diagrams first)
	@command -v poetry >/dev/null 2>&1 || { echo "Error: Poetry not found. Install: curl -sSL https://install.python-poetry.org | python3 -"; exit 1; }
	@echo "Ensuring documentation dependencies are installed..."
	@cd docs && poetry install --no-interaction --quiet
	@echo "Building MkDocs site..."
	@cd docs && poetry run mkdocs build
	@echo "✓ Documentation built at docs/site/index.html"

docs-serve: ## Serve docs locally with live reload at http://127.0.0.1:8000
	@command -v poetry >/dev/null 2>&1 || { echo "Error: Poetry not found. Install: curl -sSL https://install.python-poetry.org | python3 -"; exit 1; }
	@cd docs && poetry install --no-interaction --quiet
	@echo "Starting MkDocs server at http://127.0.0.1:8000 (live reload)..."
	@cd docs && poetry run mkdocs serve --livereload --no-strict

docs-clean: ## Remove docs build artefacts, generated diagrams, and venv
	@rm -rf docs/site/ docs/.venv/ docs/poetry.lock
	@rm -f $(CALM_DIAGRAMS_OUT)/system.md $(CALM_DIAGRAMS_OUT)/flows.md
	@echo "✓ Documentation artefacts cleaned"

docs-deploy: docs ## Build and deploy docs to GitHub Pages
	@cd docs && poetry run mkdocs gh-deploy --force
	@echo "✓ Documentation deployed to GitHub Pages"

run-local: crds ## Run the controller locally against your current kube-context
	@echo "Running banlieue controller locally (KUBECONFIG=$$KUBECONFIG)..."
	RUST_LOG="$(RUST_LOG)" cargo run -p banlieue -- controller

vsphere-live-test: ## Run the live vCenter harness against a REAL vCenter (needs VSPHERE_ENDPOINT / VSPHERE_USERNAME / VSPHERE_PASSWORD)
	@# The only coverage of the production JSON transport, TLS/BYOC and vim_rs's
	@# decoding of vCenter's object model. A vcsim-based suite cannot substitute:
	@# vim_rs's vcsim_compat requires its `xml` (SOAP) feature, which production
	@# does not use — see ADR-0014's follow-ups.
	@test -n "$$VSPHERE_ENDPOINT" || { \
	  echo "VSPHERE_ENDPOINT is unset. Example:"; \
	  echo "  VSPHERE_ENDPOINT=https://bar.foo.io/sdk \\"; \
	  echo "  VSPHERE_USERNAME='svc-banlieue@vsphere.local' \\"; \
	  echo "  VSPHERE_PASSWORD='...' \\"; \
	  echo "  [VSPHERE_CA_BUNDLE=/path/ca.pem | VSPHERE_INSECURE=true] \\"; \
	  echo "  [VSPHERE_TEMPLATE=<template-name>] \\"; \
	  echo "    make vsphere-live-test"; \
	  exit 1; }
	@echo "Running the live vCenter harness against $$VSPHERE_ENDPOINT ..."
	cargo test -p banlieue-provider-vsphere --test live_vcenter -- \
	  --ignored --nocapture --test-threads=1

vsphere-pool-claim-e2e: ## vSphere: pool -> real vCenter VMs -> claim -> release (roadmap 17's open vSphere claim-bind gap; LOCAL ONLY, never CI)
	@# Assumes banlieue is already installed and running, the named Provider
	@# is Ready, and the named VMImage is already Ready — this tests pools
	@# and claims, not the install and not the image pipeline. See
	@# tests/e2e_pool_claim.rs module docs for BANLIEUE_E2E_READINESS,
	@# _USER_DATA and _CLAIM_AS.
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" || { \
	  echo "Set all three. Example:"; \
	  echo "  export KUBECONFIG=~/dev/kubeconfig/homelab.yaml"; \
	  echo "  BANLIEUE_E2E_PROVIDER=<provider> \\"; \
	  echo "  BANLIEUE_E2E_IMAGE=<ready VMImage> \\"; \
	  echo "  BANLIEUE_E2E_CLASS=<VMClass> \\"; \
	  echo "  VSPHERE_ENDPOINT=https://bar.foo.io/sdk \\"; \
	  echo "  VSPHERE_USERNAME='svc-banlieue@vsphere.local' \\"; \
	  echo "  VSPHERE_PASSWORD='...' \\"; \
	  echo "    make vsphere-pool-claim-e2e"; \
	  echo ""; \
	  echo "BANLIEUE_E2E_NAMESPACE defaults to banlieue-system and must be the"; \
	  echo "namespace your Provider lives in — members only schedule against"; \
	  echo "Providers in their own namespace."; \
	  echo ""; \
	  echo "VSPHERE_ENDPOINT/_USERNAME/_PASSWORD are optional, but without them"; \
	  echo "the on-vCenter checks are skipped and the run proves strictly less."; \
	  exit 1; }
	@test -n "$$VSPHERE_ENDPOINT" || echo "⚠ VSPHERE_ENDPOINT unset: on-vCenter VM checks will be SKIPPED."
	@echo "Running pool -> claim -> release against provider $$BANLIEUE_E2E_PROVIDER ..."
	@echo "  This provisions real VMs; expect several minutes per test."
	cargo test -p banlieue-provider-vsphere --test e2e_pool_claim -- \
	  --ignored --nocapture --test-threads=1

proxmox-live-test: ## Run the Proxmox client against a REAL node, read-only (needs PROXMOX_ENDPOINT / PROXMOX_TOKEN_ID / PROXMOX_TOKEN_SECRET)
	@test -n "$$PROXMOX_ENDPOINT" || { \
	  echo "PROXMOX_ENDPOINT is unset. Example:"; \
	  echo "  PROXMOX_ENDPOINT=https://bar.foo.io:8006 \\"; \
	  echo "  PROXMOX_TOKEN_ID='banlieue@pve!provider' PROXMOX_TOKEN_SECRET=<uuid> \\"; \
	  echo "  PROXMOX_CA_FILE=./pve-root-ca.pem \\"; \
	  echo "    make proxmox-live-test"; \
	  exit 1; }
	@echo "Running the Proxmox client against $$PROXMOX_ENDPOINT ..."
	@cargo test -p banlieue-proxmox --test live_proxmox -- --ignored --nocapture --test-threads=1

proxmox-lifecycle-test: ## CREATES AND DESTROYS VMs on a REAL Proxmox node: clone, seed, start, delete (needs PROXMOX_* incl. PROXMOX_NODE, PROXMOX_TEMPLATE_VMID)
	@for v in PROXMOX_ENDPOINT PROXMOX_TOKEN_ID PROXMOX_TOKEN_SECRET PROXMOX_NODE PROXMOX_TEMPLATE_VMID; do \
	  eval "test -n \"\$$$$v\"" || { echo "$$v is unset. See crates/banlieue-provider-proxmox/tests/live_lifecycle.rs"; exit 1; }; \
	done
	@echo "Running the Proxmox machine lifecycle against $$PROXMOX_ENDPOINT (node $$PROXMOX_NODE, template $$PROXMOX_TEMPLATE_VMID) ..."
	@cargo test -p banlieue-provider-proxmox --test live_lifecycle -- --ignored --nocapture --test-threads=1

libvirt-live-test: ## Run the libvirt protocol harness against a REAL libvirtd (needs LIBVIRT_HOST / LIBVIRT_TLS_DIR)
	@test -n "$$LIBVIRT_HOST" || { \
	  echo "LIBVIRT_HOST is unset. Example:"; \
	  echo "  LIBVIRT_HOST=bar.foo.io \\"; \
	  echo "  LIBVIRT_TLS_DIR=~/.config/banlieue/<host>/libvirt \\"; \
	  echo "    make libvirt-live-test"; \
	  exit 1; }
	@echo "Running the libvirt protocol harness against $$LIBVIRT_HOST ..."
	@# Two tests need a fixture beyond a reachable host, and they fail loudly
	@# without it (rules/testing.md: a test that skips must never report
	@# success). That is right for the test and wrong for this target: with
	@# only LIBVIRT_HOST/LIBVIRT_TLS_DIR set — the documented invocation —
	@# they made `make libvirt-live-test` incapable of ever exiting 0, and a
	@# gate that always fails is one nobody reads.
	@#
	@# So they are SKIPPED unless their fixture is present, and the skip is
	@# announced. Skipping a test the runner names is not the failure that
	@# rule is about; silently passing one would be.
	@upload_skip=""; vol_skip=""; \
	if [ -z "$$LIBVIRT_UPLOAD_SRC" ]; then \
	  upload_skip="--skip upload_a_real_file_into_a_real_pool"; \
	  echo "  (skipping upload_a_real_file_into_a_real_pool — set LIBVIRT_UPLOAD_SRC to include it)"; \
	fi; \
	if [ -z "$$LIBVIRT_VOL" ]; then \
	  vol_skip="--skip delete_a_volume_from_a_real_pool"; \
	  echo "  (skipping delete_a_volume_from_a_real_pool — set LIBVIRT_POOL and LIBVIRT_VOL to include it)"; \
	fi; \
	cargo test -p banlieue-libvirt --test live_libvirtd -- \
	  --ignored --nocapture --test-threads=1 $$upload_skip $$vol_skip

ch-live-test: ## Run the Cloud Hypervisor client against a REAL VMM, no guest boot (ADR-0061; needs CH_BINARY / CH_FIRMWARE)
	@test -n "$$CH_BINARY" -a -n "$$CH_FIRMWARE" || { \
	  echo "CH_BINARY and CH_FIRMWARE are required. Example:"; \
	  echo "  CH_BINARY=/usr/local/bin/cloud-hypervisor \\"; \
	  echo "  CH_FIRMWARE=/opt/banlieue/firmware/ch-97eeb7b09/CLOUDHV.fd \\"; \
	  echo "    make ch-live-test"; \
	  exit 1; }
	@cargo test -p banlieue-cloud-hypervisor --test live_vmm -- --ignored --nocapture

libvirt-ek-live-test: ## Read a REAL swtpm EK certificate out of a booted guest (ADR-0045; needs LIBVIRT_HOST / LIBVIRT_TLS_DIR / LIBVIRT_SOURCE_VOLUME + swtpm on the host)
	@test -n "$$LIBVIRT_HOST" -a -n "$$LIBVIRT_SOURCE_VOLUME" || { \
	  echo "LIBVIRT_HOST and LIBVIRT_SOURCE_VOLUME are required. Example:"; \
	  echo "  LIBVIRT_HOST=bar.foo.io \\"; \
	  echo "  LIBVIRT_TLS_DIR=~/.config/banlieue/<host>/libvirt \\"; \
	  echo "  LIBVIRT_POOL=default \\"; \
	  echo "  LIBVIRT_SOURCE_VOLUME=debian-13-genericcloud-amd64.qcow2 \\"; \
	  echo "    make libvirt-ek-live-test"; \
	  exit 1; }
	@# Boots a real guest with a vTPM, waits for it to export its EK
	@# certificate, and asserts the subject CN is <domain-name>:<domain-uuid>.
	@# The host needs swtpm/swtpm-tools or the domain cannot start at all —
	@# the test says so rather than blaming the read path.
	@echo "Reading a real swtpm EK certificate on $$LIBVIRT_HOST ..."
	cargo test -p banlieue-provider-libvirt --test live_ek -- \
	  --ignored --nocapture --test-threads=1

dev-oidc-up: ## Dev cluster that authenticates you with your real GitHub account (needs GITHUB_CLIENT_ID/SECRET)
	@# GitHub is OAuth2, not OIDC — no ID token, no discovery document — so
	@# kube-apiserver cannot trust it directly. Dex bridges the two. Full
	@# explanation and the GitHub OAuth App setup:
	@#   docs/src/guides/testing-claim-authorization.md
	@./scripts/dev-oidc-kind.sh up

dev-oidc-attach: ## Retrofit OIDC onto an EXISTING kind cluster, keeping its pools and VMs (CLUSTER=<name>)
	@# `up` bakes the flags in at creation; this patches a running cluster's
	@# API server static pod instead, so a cluster that already has a Provider,
	@# a warm pool and real VMs keeps them. Needs CLUSTER=<name>.
	@./scripts/dev-oidc-kind.sh attach

dev-oidc-github-creds: ## Swap real GitHub OAuth App credentials onto an attached cluster and restart Dex
	@./scripts/dev-oidc-kind.sh github-creds

dev-oidc-login: ## Log in to the dev OIDC cluster through GitHub, and print your identity
	@./scripts/dev-oidc-kind.sh login

dev-oidc-try-claim: ## Create one honest and one impersonating claim, to see the policy decide
	@./scripts/dev-oidc-kind.sh try-claim

dev-oidc-status: ## What the dev OIDC cluster looks like and who you are on it
	@./scripts/dev-oidc-kind.sh status

dev-oidc-down: ## Delete the dev OIDC cluster and its throwaway CA
	@./scripts/dev-oidc-kind.sh down

dev-oidc-k0s-up: ## GitHub login (via Dex + a GitHub App) on an EXISTING k0s cluster; rolls each controller (SSH_USER=<sudoer>)
	@# Uses KUBECONFIG for the cluster and BANLIEUE_GITHUB_APP_CLIENT_ID/SECRET
	@# for the App. Restarts k0scontroller one controller at a time, after
	@# proving each one can reach Dex. Guide:
	@#   docs/src/guides/testing-claim-authorization.md
	@./scripts/dev-oidc-k0s.sh up

dev-oidc-k0s-login: ## Log in to the k0s cluster through GitHub and print your identity
	@./scripts/dev-oidc-k0s.sh login

dev-oidc-k0s-grant: ## Grant claim access to the identity you logged in as (nobody else)
	@./scripts/dev-oidc-k0s.sh grant

dev-oidc-k0s-status: ## Per-controller OIDC state, Dex, the local proxy, and who you are
	@./scripts/dev-oidc-k0s.sh status

dev-oidc-k0s-down: ## Restore every controller, remove Dex, the proxy and the dev CA
	@./scripts/dev-oidc-k0s.sh down

claim-live-test: ## Run the claim reconciler against a REAL API server (needs KUBECONFIG; no libvirt)
	@# The middle tier. `claim_plan` unit tests prove every decision as a
	@# pure function; this proves the three things only an apiserver can:
	@# the resourceVersion precondition really produces a 409, ownership
	@# really re-parents, and the finalizer really blocks deletion.
	@#
	@# Needs the banlieue CRDs installed and NO controller running (a live
	@# controller races the test). A throwaway kind cluster is the usual
	@# way:
	@#
	@#   kind create cluster --name banlieue-claim-test
	@#   kubectl --context kind-banlieue-claim-test apply -f deploy/crds/
	@#   make claim-live-test
	@test -n "$$KUBECONFIG" -o -f "$$HOME/.kube/config" || { \
	  echo "No kubeconfig. Point KUBECONFIG at a cluster with the banlieue CRDs."; \
	  exit 1; }
	@echo "Running the claim reconciler against $$(kubectl config current-context) ..."
	cargo test -p banlieue-controller --test live_claim -- \
	  --ignored --nocapture --test-threads=1

claim-policy-live-test: ## Run the claim subject policy (per-issuer prefixes, ADR-0047) against a REAL API server (needs KUBECONFIG)
	@# CEL in a ValidatingAdmissionPolicy: only an API server can say what it
	@# admits. Dry-run claim creates as impersonated users. The test rewrites
	@# the policy's ConfigMap and restores it, so use a scratch cluster:
	@#
	@#   kind create cluster --name banlieue-policy-test
	@#   kubectl apply --server-side -f deploy/crds/
	@#   kubectl create namespace banlieue-system
	@#   kubectl apply -f deploy/admission/virtualmachineclaim-subject-authorization.yaml
	@#   make claim-policy-live-test
	@test -n "$$KUBECONFIG" -o -f "$$HOME/.kube/config" || { \
	  echo "No kubeconfig. Point KUBECONFIG at a cluster with the CRDs and the policy."; \
	  exit 1; }
	cargo test -p banlieue-controller --test live_claim_subject_policy -- \
	  --ignored --nocapture --test-threads=1

move-fields-policy-live-test: ## Run the CloudHypervisorMachine move-fields policy (ADR-0127) against a REAL API server (needs KUBECONFIG)
	@# Only banlieue-controller may write spec.identity, spec.moveIn and
	@# spec.moveOut. Dry-run writes as impersonated identities; one fixture
	@# machine is created and deleted. Use a scratch cluster:
	@#
	@#   kind create cluster --name banlieue-policy-test
	@#   kubectl apply --server-side -f deploy/crds/
	@#   kubectl create namespace banlieue-system
	@#   kubectl apply -f deploy/admission/cloudhypervisormachine-move-fields.yaml
	@#   make move-fields-policy-live-test
	@test -n "$$KUBECONFIG" -o -f "$$HOME/.kube/config" || { \
	  echo "No kubeconfig. Point KUBECONFIG at a cluster with the CRDs and the policy."; \
	  exit 1; }
	cargo test -p banlieue-controller --test live_move_fields_policy -- \
	  --ignored --nocapture --test-threads=1

provider-ref-policy-live-test: ## Run the shared-provider admission policies (ADR-0133) against a REAL API server (needs KUBECONFIG, cluster-admin)
	@# Only banlieue-controller may set VSphereMachine spec.providerRef.namespace,
	@# and setting Provider spec.namespaceSelector needs the virtual
	@# providers/namespaceselector grant. Dry-run writes as impersonated identities;
	@# a scratch namespace and two ClusterRole/Binding pairs are created and removed.
	@# Use a scratch cluster:
	@#
	@#   kind create cluster --name banlieue-policy-test
	@#   kubectl apply --server-side -f deploy/crds/
	@#   kubectl create namespace banlieue-system
	@#   kubectl apply -f deploy/admission/machine-provider-ref.yaml
	@#   kubectl apply -f deploy/admission/provider-namespace-selector-authorization.yaml
	@#   make provider-ref-policy-live-test
	@test -n "$$KUBECONFIG" -o -f "$$HOME/.kube/config" || { \
	  echo "No kubeconfig. Point KUBECONFIG at a cluster with the CRDs and the policies."; \
	  exit 1; }
	cargo test -p banlieue-controller --test live_provider_ref_policy -- \
	  --ignored --nocapture --test-threads=1

credentialsref-policy-live-test: ## Run the Provider credentialsRef policy (CHAIN-001, ADR-0157) against a REAL API server (needs KUBECONFIG, cluster-admin)
	@# Naming a Provider's credential needs get or reference on the Secret, and
	@# only a create or a change to spec.connection is checked. Callers are
	@# impersonated without system:masters, each with the RBAC its case needs;
	@# writes are dry runs. A scratch namespace, one fixture Provider and three
	@# ClusterRole/RoleBinding pairs are created and removed. Use a scratch cluster:
	@#
	@#   kind create cluster --name banlieue-policy-test
	@#   kubectl apply --server-side -f deploy/crds/
	@#   kubectl apply -f deploy/admission/provider-credentialsref-authorization.yaml
	@#   make credentialsref-policy-live-test
	@test -n "$$KUBECONFIG" -o -f "$$HOME/.kube/config" || { \
	  echo "No kubeconfig. Point KUBECONFIG at a cluster with the CRDs and the policy."; \
	  exit 1; }
	cargo test -p banlieue-controller --test live_credentialsref_policy -- \
	  --ignored --nocapture --test-threads=1

address-live-test: ## Run duplicate-address blocking (ADR-0083) against a REAL API server (needs KUBECONFIG; no libvirt)
	@# `address_conflict` unit tests prove every decision as a pure function;
	@# this proves the reconcile acts on it: the blocked VM gets
	@# Ready=False reason=DuplicateAddress and NO infra CR, while the holder
	@# really does get a LibvirtMachine, and the block lifts once the holder
	@# is gone.
	@#
	@# Needs the banlieue CRDs installed and NO controller running:
	@#
	@#   kind create cluster --name banlieue-address-test
	@#   kubectl --context kind-banlieue-address-test apply -f deploy/crds/
	@#   make address-live-test
	@test -n "$$KUBECONFIG" -o -f "$$HOME/.kube/config" || { \
	  echo "No kubeconfig. Point KUBECONFIG at a cluster with the banlieue CRDs."; \
	  exit 1; }
	@echo "Running duplicate-address blocking against $$(kubectl config current-context) ..."
	cargo test -p banlieue-controller --test live_duplicate_address -- \
	  --ignored --nocapture --test-threads=1

.PHONY: move-live-test
move-live-test: ## Run a VirtualMachineMove through both reconcilers against a REAL API server (needs KUBECONFIG; no hosts)
	@# What the move unit tests cannot prove: admission, the move fields, the destination
	@# machine past the move-fields policy, the VM held and switched at commit, abort and
	@# the policy gate, with the controller's own RBAC. Each host is played by writing its
	@# machine's status. Needs the CRDs, the controller ServiceAccount and RBAC, the
	@# move-fields policy, and NO controller running (see live_move.rs).
	@test -n "$$KUBECONFIG" -o -f "$$HOME/.kube/config" || { \
	  echo "No kubeconfig. Point KUBECONFIG at a cluster with the banlieue CRDs."; \
	  exit 1; }
	@echo "Running the move suite against $$(kubectl config current-context) ..."
	cargo test -p banlieue-controller --test live_move -- \
	  --ignored --nocapture --test-threads=1

.PHONY: recreate-live-test
recreate-live-test: ## Run the migrationPolicy recreate round trip against a REAL API server (needs KUBECONFIG; no libvirt)
	@# What migration_tests.rs cannot prove: reconcile records the new
	@# placement before the old infra CR goes, waits while it terminates, then
	@# recreates it in the new failure domain and leaves it there. Needs the
	@# banlieue CRDs and NO controller running:
	@#
	@#   kind create cluster --name banlieue-recreate-test
	@#   kubectl --context kind-banlieue-recreate-test apply -f deploy/crds/
	@#   make recreate-live-test
	@test -n "$$KUBECONFIG" -o -f "$$HOME/.kube/config" || { \
	  echo "No kubeconfig. Point KUBECONFIG at a cluster with the banlieue CRDs."; \
	  exit 1; }
	@echo "Running the recreate round trip against $$(kubectl config current-context) ..."
	cargo test -p banlieue-controller --test live_recreate -- \
	  --ignored --nocapture --test-threads=1

.PHONY: pool-scale-live-test
pool-scale-live-test: ## Run pool scale-down, the scale subresource and the spread report against a REAL API server (needs KUBECONFIG; no hypervisor)
	@# What the pool unit tests cannot prove: `kubectl scale` reaches
	@# spec.warmReplicas through the installed CRD, a scale-down deletes
	@# provisioning members in one pass (unplaced first), and
	@# status.failureDomains and the Spread condition survive the CRD schema.
	@# Needs the banlieue CRDs and NO controller running:
	@#
	@#   kind create cluster --name banlieue-pool-scale-test
	@#   kubectl --context kind-banlieue-pool-scale-test apply -f deploy/crds/
	@#   make pool-scale-live-test
	@test -n "$$KUBECONFIG" -o -f "$$HOME/.kube/config" || { \
	  echo "No kubeconfig. Point KUBECONFIG at a cluster with the banlieue CRDs."; \
	  exit 1; }
	@echo "Running pool scaling and the spread report against $$(kubectl config current-context) ..."
	cargo test -p banlieue-controller --test live_pool_scale -- \
	  --ignored --nocapture --test-threads=1

pool-claim-e2e: ## Pool -> real libvirt domains -> claim -> release (LOCAL ONLY, never CI)
	@# The top tier, and the only one that can check ADR-0047's actual
	@# promise: after a claim is deleted, libvirtd must not still have the
	@# domain. Everything below it covers one side of that sentence.
	@#
	@# Assumes banlieue is already installed and running, the named
	@# Provider is Ready, and the named VMImage is already built — this
	@# tests pools and claims, not the install and not the image pipeline
	@# (that is `make libvirt-e2e`).
	@#
	@# No deployed cluster? A kind cluster plus the controller and provider
	@# as LOCAL BINARIES is enough and needs no image build; the recipe is
	@# in e2e_pool_claim.rs's module docs. Verified green that way.
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" || { \
	  echo "Set all three. Example:"; \
	  echo "  export KUBECONFIG=~/dev/kubeconfig/homelab.yaml"; \
	  echo "  BANLIEUE_E2E_PROVIDER=<provider> \\"; \
	  echo "  BANLIEUE_E2E_IMAGE=<ready VMImage> \\"; \
	  echo "  BANLIEUE_E2E_CLASS=<VMClass> \\"; \
	  echo "  LIBVIRT_HOST=bar.foo.io \\"; \
	  echo "  LIBVIRT_TLS_DIR=~/.config/banlieue/<host>/libvirt \\"; \
	  echo "    make pool-claim-e2e"; \
	  echo ""; \
	  echo "BANLIEUE_E2E_NAMESPACE defaults to banlieue-system and must be the"; \
	  echo "namespace your Provider lives in — members only schedule against"; \
	  echo "Providers in their own namespace."; \
	  echo ""; \
	  echo "LIBVIRT_HOST/LIBVIRT_TLS_DIR are optional, but without them the"; \
	  echo "on-host checks are skipped and the run proves strictly less."; \
	  exit 1; }
	@test -n "$$LIBVIRT_HOST" || echo "⚠ LIBVIRT_HOST unset: on-host domain checks will be SKIPPED."
	@echo "Running pool -> claim -> release against provider $$BANLIEUE_E2E_PROVIDER ..."
	@echo "  This provisions real VMs; expect several minutes per test."
	cargo test -p banlieue-provider-libvirt --test e2e_pool_claim -- \
	  --ignored --nocapture --test-threads=1

provider-bench: ## Benchmark one provider through the VirtualMachine API (docs/src/providers/comparison.md; LOCAL ONLY)
	@# Creates VirtualMachines on the cluster in KUBECONFIG and logs in over
	@# SSH; the runner must reach the guests' addresses, or set
	@# BANLIEUE_BENCH_GUEST=none to stop at GuestReady. Results are appended
	@# to target/provider-bench/<label>.jsonl; render them with
	@# scripts/provider-bench-table.py.
	@test -n "$$BANLIEUE_BENCH_PROVIDER" -a -n "$$BANLIEUE_BENCH_IMAGE" -a -n "$$BANLIEUE_BENCH_CLASS" -a -n "$$BANLIEUE_BENCH_LABEL" || { \
	  echo "Set BANLIEUE_BENCH_PROVIDER, BANLIEUE_BENCH_IMAGE, BANLIEUE_BENCH_CLASS and"; \
	  echo "BANLIEUE_BENCH_LABEL (cloud-hypervisor | libvirt | vsphere | proxmox | azure | ec2)."; \
	  echo "See crates/banlieue-controller/tests/bench_provider.rs."; \
	  exit 1; }
	cargo test -p banlieue-controller --test bench_provider -- --ignored --nocapture

ch-pool-timings: ## Cloud Hypervisor: stage-by-stage timings of a GuestReady VirtualMachinePool, claims and release (docs/src/reference/cloud-hypervisor-pool-timings.md; LOCAL ONLY)
	@# Creates a pool and claims on the cluster in KUBECONFIG, reads each
	@# host's journal and each guest's over SSH. Settings: the module docs of
	@# scripts/ch-pool-timings.py. Output: target/ch-pool-timings/<UTC time>/.
	@test -n "$$BANLIEUE_POOLTIME_CLASS" -a -n "$$BANLIEUE_POOLTIME_IMAGE" -a -n "$$BANLIEUE_POOLTIME_USER_DATA" || { \
	  echo "Set BANLIEUE_POOLTIME_CLASS, BANLIEUE_POOLTIME_IMAGE and BANLIEUE_POOLTIME_USER_DATA"; \
	  echo "(and, for subject claims, BANLIEUE_POOLTIME_SUBJECT_CONTEXT and _SUBJECT_ID)."; \
	  echo "See scripts/ch-pool-timings.py."; \
	  exit 1; }
	@out=$${BANLIEUE_POOLTIME_OUT:-target/ch-pool-timings/$$(date -u +%Y%m%dT%H%M%SZ)}; \
	  BANLIEUE_POOLTIME_OUT=$$out scripts/ch-pool-timings.py run && \
	  BANLIEUE_POOLTIME_OUT=$$out scripts/ch-pool-timings.py journal && \
	  BANLIEUE_POOLTIME_OUT=$$out scripts/ch-pool-timings.py report

# ch-host-install-test from a non-Linux workstation: a Linux KVM host
# (user@host) to sync the tree to and run on. Empty runs locally. Never
# commit a real host here; pass it on the command line.
CH_HOST_TEST_REMOTE      ?=
# Where the tree goes on that host, relative to its home directory.
CH_HOST_TEST_DIR         ?= builds/banlieue
# Prepended to PATH there, so cargo is found in a non-login shell.
CH_HOST_TEST_REMOTE_PATH ?= $$HOME/.cargo/bin

ch-host-install-test: ## Cloud Hypervisor: `banlieue host cloud-hypervisor install` as root in a Debian 13 container: host-supplied packages, install, idempotence, read-only verbs, selftest, fail-closed pin, version floor (needs /dev/kvm and a rootful container runtime)
	@# ADR-0067, ADR-0084; roadmap 09 phase 10. Builds as you; the container runs as
	@# root and is removed afterwards. CH_HOST_ARTIFACTS_DIR=<dir> installs
	@# the pinned release from local files instead of downloading it.
	@# The provider crate is Linux-only and the test needs /dev/kvm: from a
	@# Mac, set CH_HOST_TEST_REMOTE=user@host to sync the tree to a Linux KVM
	@# host and run it there.
	@if [ -n "$(CH_HOST_TEST_REMOTE)" ]; then \
	  echo "==> syncing to $(CH_HOST_TEST_REMOTE):$(CH_HOST_TEST_DIR)"; \
	  rsync -az --delete --exclude target --exclude docs/site ./ "$(CH_HOST_TEST_REMOTE):$(CH_HOST_TEST_DIR)/" && \
	  ssh -t "$(CH_HOST_TEST_REMOTE)" 'cd $(CH_HOST_TEST_DIR) && export PATH="$(CH_HOST_TEST_REMOTE_PATH):$$PATH" && \
	    cargo build -p banlieue && \
	    BANLIEUE_BINARY=target/debug/banlieue CH_HOST_ARTIFACTS_DIR="$(CH_HOST_ARTIFACTS_DIR)" \
	    CONTAINER_RUNTIME="$(or $(CONTAINER_RUNTIME),sudo podman)" scripts/test-ch-host-install.sh'; \
	  exit $$?; \
	fi; \
	if [ "$$(uname -s)" != Linux ]; then \
	  echo "ch-host-install-test needs Linux and /dev/kvm (the Cloud Hypervisor provider is Linux-only)."; \
	  echo "From this machine: make ch-host-install-test CH_HOST_TEST_REMOTE=user@kvm-host"; \
	  exit 1; \
	fi
	cargo build -p banlieue
	BANLIEUE_BINARY=target/debug/banlieue scripts/test-ch-host-install.sh

ch-polkit-test: ## Cloud Hypervisor: run the host polkit rule against its allow/deny cases (needs node)
	node scripts/test-cloud-hypervisor-polkit.js

hostca-policy-test: ## Evaluate the Provider hostCa admission policy (ADR-0143) offline as CEL (needs: pip install cel-python pyyaml)
	python3 scripts/test-provider-hostca-policy.py

ektrustbundle-policy-test: ## Evaluate the Provider ekTrustBundle admission policy offline as CEL, incl. a hostCa-only and an ec2 Provider (needs: pip install cel-python pyyaml)
	python3 scripts/test-provider-ektrustbundle-policy.py

azure-governance-policy-test: ## Evaluate the azure Provider governance admission policy (ADR-0172) offline as CEL (needs: pip install cel-python pyyaml)
	python3 scripts/test-provider-azure-governance-policy.py

azure-custom-data-policy-test: ## Evaluate the AzureVirtualMachine user-data size admission policy (ADR-0164) offline as CEL (needs: pip install cel-python pyyaml)
	python3 scripts/test-azurevirtualmachine-custom-data-policy.py

ec2-governance-policy-test: ## Evaluate the ec2 Provider extra-tags admission policy (ADR-0174) offline as CEL (needs: pip install cel-python pyyaml)
	python3 scripts/test-provider-ec2-governance-policy.py

ec2-attestation-keys-policy-test: ## Evaluate the EC2Machine EK-public-key admission policy (ADR-0167) offline as CEL (needs: pip install cel-python pyyaml)
	python3 scripts/test-ec2machine-attestation-keys-policy.py

enclave-measurements-policy-test: ## Evaluate the VMImage enclave-measurements admission policy (ADR-0187) offline as CEL (needs: pip install cel-python pyyaml)
	python3 scripts/test-vmimage-enclave-measurements-policy.py

ec2-hosts-finalizer-policy-test: ## Evaluate the Provider ec2-hosts finalizer admission policy (ADR-0196) offline as CEL (needs: pip install cel-python pyyaml)
	python3 scripts/test-provider-ec2-hosts-finalizer-policy.py

lambda-microvms-policy-test: ## Evaluate the lambda-microvms Provider, LambdaMicrovmMachine and VMImage admission policies (ADR-0169) offline as CEL (needs: pip install cel-python pyyaml)
	python3 scripts/test-lambda-microvms-policies.py

# ----- EC2 live e2e (roadmap 24) ---------------------------------------------
# Against a real cluster running banlieue AND a real AWS account; LOCAL ONLY,
# never CI. The provider runs as production runs it (the operator's workload,
# its projected token); the suites check the account from outside it with a
# read-only observer whose credentials you supply (AWS_ACCESS_KEY_ID,
# AWS_SECRET_ACCESS_KEY, AWS_SESSION_TOKEN, or AWS_ROLE_ARN with
# AWS_WEB_IDENTITY_TOKEN_FILE): ec2:DescribeInstances, ec2:DescribeVolumes,
# ec2:GetConsoleOutput, ec2:GetInstanceTpmEkPub. Every setting is in the
# tests' module docs (crates/banlieue-provider-ec2/tests/e2e_*.rs).
#
# $(call EC2_E2E_HELP,<class variable>,<target>,<test file>)
EC2_E2E_HELP = \
  echo "Set at least BANLIEUE_E2E_PROVIDER, BANLIEUE_E2E_IMAGE and $(1), plus the"; \
  echo "observer's AWS credentials. Example:"; \
  echo "  export KUBECONFIG=~/.kube/<cluster>.yaml"; \
  echo "  BANLIEUE_E2E_PROVIDER=ec2-cc BANLIEUE_E2E_IMAGE=kairos-ec2 $(1)=<VMClass>"; \
  echo "  BANLIEUE_E2E_ZONES=ca-central-1a,ca-central-1b"; \
  echo "  AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_SESSION_TOKEN=..."; \
  echo "    make $(2)"; \
  echo "See crates/banlieue-provider-ec2/tests/$(3).rs for the rest."; \
  exit 1

ec2-e2e: ## EC2: VM with userData -> one hardened instance, GuestReady, address, power off/on -> delete leaves no instance or volume (roadmap 24 stop condition; LOCAL ONLY, never CI)
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" || { \
	  $(call EC2_E2E_HELP,BANLIEUE_E2E_CLASS,ec2-e2e,e2e_machine); }
	cargo test -p banlieue-provider-ec2 --test e2e_machine -- \
	  --ignored --nocapture --test-threads=1

ec2-mac-e2e: ## EC2: macOS VM on a Mac Dedicated Host -> GuestReady, power off/on, delete (roadmap 28 phase G; each new host BILLS 24 HOURS, needs BANLIEUE_E2E_MAC_ACCEPT_COST=yes; two hosts: about US$47, 50 min; BANLIEUE_E2E_MAC_ONE_HOST=yes: about US$23.50, 2 h 20 m to 5 h 20 m; LOCAL ONLY, never CI)
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" || { \
	  echo "Each Mac host bills at least 24 hours: BANLIEUE_E2E_MAC_ACCEPT_COST=yes accepts that."; \
	  echo "  default, maxHosts 2 or more:                   about US\$$47.00, about 50 minutes"; \
	  echo "  BANLIEUE_E2E_MAC_ONE_HOST=yes, maxHosts 1:     about US\$$23.50, about 2 h 20 m, at worst"; \
	  echo "                                                 about 5 h 20 m (it waits for the scrub)"; \
	  $(call EC2_E2E_HELP,BANLIEUE_E2E_CLASS,ec2-mac-e2e,e2e_mac); }
	cargo test -p banlieue-provider-ec2 --test e2e_mac -- \
	  --ignored --nocapture --test-threads=1

ec2-pool-e2e: ## EC2: GuestReady pool warms across two zones -> claim binds -> refill -> release terminates (roadmap 24 phase F; LOCAL ONLY, never CI)
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" -a -n "$$BANLIEUE_E2E_ZONES" || { \
	  $(call EC2_E2E_HELP,BANLIEUE_E2E_CLASS,ec2-pool-e2e,e2e_pool); }
	cargo test -p banlieue-provider-ec2 --test e2e_pool -- \
	  --ignored --nocapture --test-threads=1 a_guest_ready_pool

ec2-sealed-pool-e2e: ## EC2: tpmEnabled GuestReady pool on NitroTPM -> members from one AMI have distinct EK public keys, refills (roadmap 24 phase F; LOCAL ONLY, never CI)
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_TPM_CLASS" -a -n "$$BANLIEUE_E2E_ZONES" || { \
	  $(call EC2_E2E_HELP,BANLIEUE_E2E_TPM_CLASS,ec2-sealed-pool-e2e,e2e_pool); }
	cargo test -p banlieue-provider-ec2 --test e2e_pool -- \
	  --ignored --nocapture --test-threads=1 a_sealed_pool

# $(call EC2_ORPHAN_E2E,<test name, or nothing for all>): the orphan suite with
# the two shell lines that stop and start the provider. Unless
# BANLIEUE_E2E_PROVIDER_STOP / _START are set, they are
# scripts/ec2-e2e-provider.sh stop|start, which pause the Provider, scale its
# Deployment to zero and kill the pod, then the reverse.
EC2_ORPHAN_E2E = \
	BANLIEUE_E2E_PROVIDER_STOP="$${BANLIEUE_E2E_PROVIDER_STOP:-$(CURDIR)/scripts/ec2-e2e-provider.sh stop}" \
	BANLIEUE_E2E_PROVIDER_START="$${BANLIEUE_E2E_PROVIDER_START:-$(CURDIR)/scripts/ec2-e2e-provider.sh start}" \
	  cargo test -p banlieue-provider-ec2 --test e2e_orphan -- \
	  --ignored --nocapture --test-threads=1 $(1)

ec2-orphan-e2e: ## EC2: restart the provider mid-create -> one instance; lose its record -> adopted by tag; orphan one -> the sweep ends it after its grace and nothing else, 25 to 45 min (roadmap 24 definition of done; CHANGES the cluster: pauses and scales the Provider's workload; LOCAL ONLY)
	@# The observer's credentials must last the whole run: an hour.
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" || { \
	  $(call EC2_E2E_HELP,BANLIEUE_E2E_CLASS,ec2-orphan-e2e,e2e_orphan); }
	$(call EC2_ORPHAN_E2E,)

ec2-adoption-e2e: ## EC2: ec2-orphan-e2e's adoption by tag alone, 1 to 4 min; also for a nitroEnclave class and image in BANLIEUE_E2E_CLASS and BANLIEUE_E2E_IMAGE (CHANGES the cluster, as ec2-orphan-e2e; LOCAL ONLY)
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" || { \
	  $(call EC2_E2E_HELP,BANLIEUE_E2E_CLASS,ec2-adoption-e2e,e2e_orphan); }
	$(call EC2_ORPHAN_E2E,a_restarted_provider_adopts_an_unrecorded_instance_by_its_tag)

ec2-sealing-isolation-e2e: ## EC2: a sealed member's root volume copied to a new instance does not unlock under its NitroTPM; the original still does (ADR-0167 Decision 4; needs the actor role; LOCAL ONLY, never CI)
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_TPM_CLASS" -a -n "$$BANLIEUE_E2E_ACTOR_ROLE_ARN" || { \
	  echo "Also set BANLIEUE_E2E_ACTOR_ROLE_ARN (deploy/provider-ec2/iam/e2e/)."; $(call EC2_E2E_HELP,BANLIEUE_E2E_TPM_CLASS,ec2-sealing-isolation-e2e,e2e_sealing_isolation); }
	cargo test -p banlieue-provider-ec2 --test e2e_sealing_isolation -- \
	  --ignored --nocapture --test-threads=1

ec2-e2e-all: ec2-e2e ec2-pool-e2e ec2-sealed-pool-e2e ec2-orphan-e2e ec2-sealing-isolation-e2e ## EC2: every live e2e suite above, in order (LOCAL ONLY, never CI)

# ----- EC2 Nitro Enclaves live e2e (roadmap 27 phase F) ----------------------
# As above, in ca-central-1 or ca-west-1 only (the suites refuse any other
# region). BANLIEUE_E2E_ENCLAVE_IMAGE is a VMImage with a measured
# enclaveImage; for ec2-enclave-e2e it must be the test enclave image whose
# contract tests/e2e_enclave.rs documents. ec2-enclave-stopped-e2e takes
# BANLIEUE_E2E_ENCLAVE_STOPPING_IMAGE instead: one whose EIF exits on its own
# (tests/e2e_enclave_stopped.rs). Every setting is in the tests'
# module docs (crates/banlieue-provider-ec2/tests/e2e_enclave*.rs).
#
# $(call EC2_ENCLAVE_E2E_HELP,<variables>,<target>,<test file>)
EC2_ENCLAVE_E2E_HELP = \
  echo "Set BANLIEUE_E2E_PROVIDER and $(1), plus the observer's AWS"; \
  echo "credentials. Example:"; \
  echo "  export KUBECONFIG=~/.kube/<cluster>.yaml"; \
  echo "  BANLIEUE_E2E_PROVIDER=ec2-cc BANLIEUE_E2E_ENCLAVE_IMAGE=kairos-ec2-enclave"; \
  echo "  BANLIEUE_E2E_ENCLAVE_CLASS=ec2-enclave-small BANLIEUE_E2E_ZONES=ca-central-1a,ca-central-1b"; \
  echo "  AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_SESSION_TOKEN=..."; \
  echo "    make $(2)"; \
  echo "See crates/banlieue-provider-ec2/tests/$(3).rs for the rest."; \
  exit 1

ec2-enclave-e2e: ## EC2: Nitro Enclave VM -> GuestReady with EnclaveRunning; in-enclave attestation verifies against the AWS root with the published PCRs; a PCR0-bound KMS key decrypts for the enclave, refuses the parent -> delete leaves nothing (roadmap 27 phase F; needs the actor role and the test EIF; LOCAL ONLY, never CI)
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_ENCLAVE_IMAGE" -a -n "$$BANLIEUE_E2E_ENCLAVE_CLASS" -a -n "$$BANLIEUE_E2E_ACTOR_ROLE_ARN" || { \
	  $(call EC2_ENCLAVE_E2E_HELP,BANLIEUE_E2E_ENCLAVE_IMAGE BANLIEUE_E2E_ENCLAVE_CLASS BANLIEUE_E2E_ACTOR_ROLE_ARN,ec2-enclave-e2e,e2e_enclave); }
	cargo test -p banlieue-provider-ec2 --test e2e_enclave -- \
	  --ignored --nocapture --test-threads=1

ec2-enclave-pool-e2e: ## EC2: Nitro Enclave GuestReady pool warms across two zones, every member EnclaveRunning -> claim mirrors it -> refill -> release terminates (roadmap 27 phase F; LOCAL ONLY, never CI)
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_ENCLAVE_IMAGE" -a -n "$$BANLIEUE_E2E_ENCLAVE_CLASS" -a -n "$$BANLIEUE_E2E_ZONES" || { \
	  $(call EC2_ENCLAVE_E2E_HELP,BANLIEUE_E2E_ENCLAVE_IMAGE BANLIEUE_E2E_ENCLAVE_CLASS BANLIEUE_E2E_ZONES,ec2-enclave-pool-e2e,e2e_enclave_pool); }
	cargo test -p banlieue-provider-ec2 --test e2e_enclave_pool -- \
	  --ignored --nocapture --test-threads=1

ec2-enclave-refusal-e2e: ## EC2: a nitroEnclave class on a type without enclaves stays unscheduled (NitroEnclavesUnsupported); an enclaveImage on a class without one (EnclaveImageWithoutEnclave); nothing created (roadmap 27 phase F; LOCAL ONLY, never CI)
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" -a -n "$$BANLIEUE_E2E_ENCLAVE_IMAGE" -a -n "$$BANLIEUE_E2E_ENCLAVE_UNSUPPORTED_CLASS" -a -n "$$BANLIEUE_E2E_ZONES" || { \
	  $(call EC2_ENCLAVE_E2E_HELP,BANLIEUE_E2E_IMAGE BANLIEUE_E2E_CLASS BANLIEUE_E2E_ENCLAVE_IMAGE BANLIEUE_E2E_ENCLAVE_UNSUPPORTED_CLASS BANLIEUE_E2E_ZONES,ec2-enclave-refusal-e2e,e2e_enclave_refusal); }
	cargo test -p banlieue-provider-ec2 --test e2e_enclave_refusal -- \
	  --ignored --nocapture --test-threads=1

ec2-enclave-stopped-e2e: ## EC2: an EIF that exits -> EnclaveRunning=False (EnclaveStopped) within a steady pass, Ready unchanged, never restarted; a pool replaces the unclaimed member and keeps the claimed one (roadmap 27 phase F; needs a test EIF that exits; 30 to 60 min; LOCAL ONLY, never CI)
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_ENCLAVE_STOPPING_IMAGE" -a -n "$$BANLIEUE_E2E_ENCLAVE_CLASS" -a -n "$$BANLIEUE_E2E_ZONES" || { \
	  $(call EC2_ENCLAVE_E2E_HELP,BANLIEUE_E2E_ENCLAVE_STOPPING_IMAGE BANLIEUE_E2E_ENCLAVE_CLASS BANLIEUE_E2E_ZONES,ec2-enclave-stopped-e2e,e2e_enclave_stopped); }
	cargo test -p banlieue-provider-ec2 --test e2e_enclave_stopped -- \
	  --ignored --nocapture --test-threads=1

ec2-enclave-lifecycle-e2e: ## EC2: an enclave machine powered off and on runs its enclave again on a new boot; an enclave class on an image without an EIF carves CPUs and memory and starts nothing (roadmap 27 phase F; about 20 min; LOCAL ONLY, never CI)
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_ENCLAVE_IMAGE" -a -n "$$BANLIEUE_E2E_ENCLAVE_CLASS" -a -n "$$BANLIEUE_E2E_ZONES" || { \
	  $(call EC2_ENCLAVE_E2E_HELP,BANLIEUE_E2E_IMAGE BANLIEUE_E2E_ENCLAVE_IMAGE BANLIEUE_E2E_ENCLAVE_CLASS BANLIEUE_E2E_ZONES,ec2-enclave-lifecycle-e2e,e2e_enclave_lifecycle); }
	cargo test -p banlieue-provider-ec2 --test e2e_enclave_lifecycle -- \
	  --ignored --nocapture --test-threads=1

# ----- Lambda MicroVMs live tests (roadmap 25) -------------------------------
# Against a real AWS account (and, for the e2e suites, a real cluster running
# banlieue); LOCAL ONLY, never CI. As on EC2, the suites check the account
# from outside the provider with a read-only observer whose credentials you
# supply (AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_SESSION_TOKEN, or
# AWS_ROLE_ARN with AWS_WEB_IDENTITY_TOKEN_FILE): lambda:GetMicrovm and
# lambda:ListMicrovms. Every setting is in the tests' module docs
# (crates/banlieue-provider-lambda-microvms/tests/e2e_*.rs,
# crates/banlieue-aws/tests/live_lambda_microvms.rs).
#
# $(call LAMBDA_MICROVMS_E2E_HELP,<target>,<test file>)
LAMBDA_MICROVMS_E2E_HELP = \
  echo "Set BANLIEUE_E2E_PROVIDER, BANLIEUE_E2E_IMAGE, BANLIEUE_E2E_CLASS and"; \
  echo "BANLIEUE_E2E_IMAGE_ARN, plus the observer's AWS credentials. Example:"; \
  echo "  export KUBECONFIG=~/.kube/<cluster>.yaml"; \
  echo "  BANLIEUE_E2E_PROVIDER=lambda-cc BANLIEUE_E2E_IMAGE=sandbox-microvm BANLIEUE_E2E_CLASS=microvm-small"; \
  echo "  BANLIEUE_E2E_IMAGE_ARN=arn:aws:lambda:ca-central-1:111122223333:microvm-image:<image>"; \
  echo "  AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_SESSION_TOKEN=..."; \
  echo "    make $(1)"; \
  echo "See crates/banlieue-provider-lambda-microvms/tests/$(2).rs for the rest."; \
  exit 1

lambda-microvms-e2e: ## Lambda MicroVMs: VM -> one MicroVM, GuestReady, endpoint address, suspend/resume -> delete terminates it (roadmap 25; LOCAL ONLY, never CI)
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" -a -n "$$BANLIEUE_E2E_IMAGE_ARN" || { \
	  $(call LAMBDA_MICROVMS_E2E_HELP,lambda-microvms-e2e,e2e_machine); }
	cargo test -p banlieue-provider-lambda-microvms --test e2e_machine -- \
	  --ignored --nocapture

lambda-microvms-pool-e2e: ## Lambda MicroVMs: GuestReady pool warms -> claim binds -> refill -> release; warm members recycled before they expire (roadmap 25 phase F; LOCAL ONLY, never CI)
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" -a -n "$$BANLIEUE_E2E_IMAGE_ARN" || { \
	  $(call LAMBDA_MICROVMS_E2E_HELP,lambda-microvms-pool-e2e,e2e_pool_claim); }
	cargo test -p banlieue-provider-lambda-microvms --test e2e_pool_claim -- \
	  --ignored --nocapture --test-threads=1

lambda-microvms-orphan-e2e: ## Lambda MicroVMs: restart the provider mid-create -> the same MicroVM; orphan one -> the sweep ends it and nothing else, about 30 min (roadmap 25; CHANGES the cluster: pauses and scales the Provider's workload; LOCAL ONLY)
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" -a -n "$$BANLIEUE_E2E_IMAGE_ARN" || { \
	  $(call LAMBDA_MICROVMS_E2E_HELP,lambda-microvms-orphan-e2e,e2e_orphan); }
	BANLIEUE_E2E_PROVIDER_WORKLOAD="$${BANLIEUE_E2E_PROVIDER_WORKLOAD:-banlieue-provider-lambda-microvms-$$BANLIEUE_E2E_PROVIDER}" \
	BANLIEUE_E2E_PROVIDER_STOP="$${BANLIEUE_E2E_PROVIDER_STOP:-$(CURDIR)/scripts/ec2-e2e-provider.sh stop}" \
	BANLIEUE_E2E_PROVIDER_START="$${BANLIEUE_E2E_PROVIDER_START:-$(CURDIR)/scripts/ec2-e2e-provider.sh start}" \
	  cargo test -p banlieue-provider-lambda-microvms --test e2e_orphan -- \
	  --ignored --nocapture --test-threads=1

lambda-microvms-live-test: ## Lambda MicroVMs: banlieue-aws's client against the real service (images, quota, run/suspend/resume/terminate of one MicroVM); no cluster (roadmap 25 phase B; LOCAL ONLY, never CI)
	@test -n "$$AWS_REGION" -a -n "$$BANLIEUE_LIVE_MICROVM_IMAGE_ARN" || { \
	  echo "Set AWS_REGION, BANLIEUE_LIVE_MICROVM_IMAGE_ARN and credentials; see"; \
	  echo "crates/banlieue-aws/tests/live_lambda_microvms.rs for the rest."; \
	  exit 1; }
	cargo test -p banlieue-aws --test live_lambda_microvms -- \
	  --ignored --test-threads=1

# The sample build context, zipped reproducibly: fixed modes and mtimes, a
# fixed file order, no extra fields. Prints the sha256 a VMImage's
# BuildContext checksum names.
LAMBDA_MICROVMS_CONTEXT_DIR ?= examples/lambda-microvms-context
LAMBDA_MICROVMS_CONTEXT_FILES ?= Dockerfile server.py
LAMBDA_MICROVMS_CONTEXT_ZIP ?= $(CURDIR)/target/lambda-microvms-context.zip

lambda-microvms-context-zip: ## Zip the sample Lambda MicroVMs build context reproducibly into LAMBDA_MICROVMS_CONTEXT_ZIP and print its sha256 (examples/lambda-microvms-context/README.md)
	@set -eu; \
	  work=$$(mktemp -d); trap 'rm -rf "$$work"' EXIT; \
	  for f in $(LAMBDA_MICROVMS_CONTEXT_FILES); do cp "$(LAMBDA_MICROVMS_CONTEXT_DIR)/$$f" "$$work/$$f"; done; \
	  mkdir -p "$$(dirname "$(LAMBDA_MICROVMS_CONTEXT_ZIP)")"; rm -f "$(LAMBDA_MICROVMS_CONTEXT_ZIP)"; \
	  cd "$$work"; chmod 0644 $(LAMBDA_MICROVMS_CONTEXT_FILES); \
	  TZ=UTC touch -t 198001010000.00 $(LAMBDA_MICROVMS_CONTEXT_FILES); \
	  TZ=UTC zip -X -D -q "$(LAMBDA_MICROVMS_CONTEXT_ZIP)" $(LAMBDA_MICROVMS_CONTEXT_FILES); \
	  if command -v sha256sum >/dev/null 2>&1; then sum=$$(sha256sum "$(LAMBDA_MICROVMS_CONTEXT_ZIP)"); \
	  else sum=$$(shasum -a 256 "$(LAMBDA_MICROVMS_CONTEXT_ZIP)"); fi; \
	  echo "$(LAMBDA_MICROVMS_CONTEXT_ZIP)"; \
	  echo "checksum: sha256:$${sum%% *}"

provider-connection-policy-test: ## Evaluate the Provider connection admission policy's ec2 and azure token-destination rules offline as CEL (needs: pip install cel-python pyyaml)
	python3 scripts/test-provider-connection-policy.py

ch-e2e: ## Cloud Hypervisor: VM -> guest with an address -> delete leaves nothing on the host (ON THE HOST, never CI)
	@# Runs on the Cloud Hypervisor host itself: the unit, the tap and the
	@# directories it checks are there. Assumes the controller and this
	@# host's provider are running, the Provider is Ready, and the VMImage is
	@# ready for it (tests/e2e_machine.rs module docs).
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" -a -n "$$BANLIEUE_E2E_STORAGE_DIR" || { \
	  echo "Set all four. Example:"; \
	  echo "  export KUBECONFIG=~/.kube/<cluster>.yaml"; \
	  echo "  BANLIEUE_E2E_PROVIDER=<this host's Provider> \\"; \
	  echo "  BANLIEUE_E2E_IMAGE=<VMImage ready for it> \\"; \
	  echo "  BANLIEUE_E2E_CLASS=<VMClass> \\"; \
	  echo "  BANLIEUE_E2E_STORAGE_DIR=/srv/banlieue/ch \\"; \
	  echo "    make ch-e2e"; \
	  exit 1; }
	cargo test -p banlieue-provider-cloud-hypervisor --test e2e_machine -- \
	  --ignored --nocapture --test-threads=1

ch-pool-claim-e2e: ## Cloud Hypervisor: pool -> warm guests -> claim -> release leaves nothing on the host; prints the warm-up time (ON THE HOST, never CI)
	@# Roadmap 17 phase G (ADR-0046/0047). Assumes the controller and this
	@# host's provider are running (tests/e2e_pool_claim.rs module docs).
	@# Phase G itself: BANLIEUE_E2E_READINESS=GuestReady with a tpmEnabled
	@# class, a Deferred image and BANLIEUE_E2E_USER_DATA=<install cloud-config>.
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" -a -n "$$BANLIEUE_E2E_STORAGE_DIR" || { \
	  echo "Set BANLIEUE_E2E_PROVIDER, BANLIEUE_E2E_IMAGE, BANLIEUE_E2E_CLASS and"; \
	  echo "BANLIEUE_E2E_STORAGE_DIR (see tests/e2e_pool_claim.rs)."; \
	  exit 1; }
	cargo test -p banlieue-provider-cloud-hypervisor --test e2e_pool_claim -- \
	  --ignored --nocapture --test-threads=1

ch-pool-spread-e2e: ## Cloud Hypervisor: a pool across several hosts spreads, scales through the subresource, sheds provisioning surplus at once, reports a cordoned host, and Spread claims take one member per host (LOCAL ONLY, never CI)
	@# ADR-0046 Decisions 12 and 13, ADR-0182, ADR-0135. Assumes the controller and one
	@# provider per host are running, each Provider Ready with one failure
	@# domain (tests/e2e_pool_spread.rs module docs). Cordons and uncordons the
	@# first Provider named.
	@test -n "$$BANLIEUE_E2E_PROVIDERS" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" || { \
	  echo "Set BANLIEUE_E2E_PROVIDERS (comma-separated, one per host), BANLIEUE_E2E_IMAGE"; \
	  echo "and BANLIEUE_E2E_CLASS (see tests/e2e_pool_spread.rs)."; \
	  exit 1; }
	cargo test -p banlieue-provider-cloud-hypervisor --test e2e_pool_spread -- \
	  --ignored --nocapture --test-threads=1

azure-pool-claim-e2e: ## Azure: pool -> VMs across zones -> claim -> release leaves nothing at ARM; prints warm-up, refill and release times (LOCAL ONLY, never CI)
	@# Roadmap 23 phase F (ADR-0046/0047, ADR-0164). Assumes the controller and
	@# the Provider's azure provider are running; ARM is read as the provider's
	@# identity (tests/e2e_pool_claim.rs module docs). Creates a few VMs.
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" || { \
	  echo "Set BANLIEUE_E2E_PROVIDER, BANLIEUE_E2E_IMAGE, BANLIEUE_E2E_CLASS and"; \
	  echo "AZURE_FEDERATED_TOKEN_FILE or AZURE_ACCESS_TOKEN_FILE (see tests/e2e_pool_claim.rs)."; \
	  exit 1; }
	@test -n "$$AZURE_FEDERATED_TOKEN_FILE$$AZURE_ACCESS_TOKEN_FILE" || { \
	  echo "Set AZURE_FEDERATED_TOKEN_FILE (a token for the provider's ServiceAccount,"; \
	  echo "audience api://AzureADTokenExchange) or AZURE_ACCESS_TOKEN_FILE."; \
	  exit 1; }
	cargo test -p banlieue-provider-azure --test e2e_pool_claim -- \
	  --ignored --nocapture --test-threads=1

ch-gpu-e2e: ## Cloud Hypervisor: a GPU through VFIO -> sandboxed VMM, driver works -> second machine waits -> released in turn (ON THE HOST, as root, never CI)
	@# Creates CloudHypervisorMachines directly (tests/e2e_gpu.rs module docs).
	@# Needs a host device class with exactly one GPU on vfio-pci, and a network
	@# class with a route to the Ubuntu archive for the guest's driver install.
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_BOOT_IMAGE" -a -n "$$BANLIEUE_E2E_STORAGE_CLASS" -a -n "$$BANLIEUE_E2E_NETWORK_CLASS" -a -n "$$BANLIEUE_E2E_STORAGE_DIR" -a -n "$$BANLIEUE_E2E_DEVICE_CLASS" || { \
	  echo "Set BANLIEUE_E2E_PROVIDER, BANLIEUE_E2E_BOOT_IMAGE, BANLIEUE_E2E_STORAGE_CLASS,"; \
	  echo "BANLIEUE_E2E_NETWORK_CLASS, BANLIEUE_E2E_STORAGE_DIR and BANLIEUE_E2E_DEVICE_CLASS"; \
	  echo "(see tests/e2e_gpu.rs)."; \
	  exit 1; }
	cargo test -p banlieue-provider-cloud-hypervisor --test e2e_gpu -- \
azure-sealing-isolation-e2e: ## Azure: a sealed member's disk does not unlock under a fresh vTPM; records the snapshot route (LOCAL ONLY, never CI)
	@# Roadmap 23 phase F (ADR-0088, ADR-0165 Decision 4). Assumes banlieue is
	@# serving the Provider and `az login` as a principal that may snapshot,
	@# create disks and VMs in its resource group; needs azcopy
	@# (tests/e2e_sealing_isolation.rs module docs). Creates three VMs.
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" || { \
	  echo "Set BANLIEUE_E2E_PROVIDER, BANLIEUE_E2E_IMAGE (sealed, with the probe) and"; \
	  echo "BANLIEUE_E2E_CLASS (tpmEnabled); see tests/e2e_sealing_isolation.rs."; \
	  exit 1; }
	cargo test -p banlieue-provider-azure --test e2e_sealing_isolation -- \
	  --ignored --nocapture --test-threads=1

ch-vtpm-e2e: ## Cloud Hypervisor: tpmEnabled machine -> own swtpm, host-minted EK -> delete leaves no TPM unit (ON THE HOST, never CI)
	@# Creates a CloudHypervisorMachine directly (tests/e2e_vtpm.rs module
	@# docs). Needs this host's Provider declaring `vtpm` and a [tpm] section.
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_BOOT_IMAGE" -a -n "$$BANLIEUE_E2E_STORAGE_CLASS" -a -n "$$BANLIEUE_E2E_NETWORK_CLASS" -a -n "$$BANLIEUE_E2E_STORAGE_DIR" || { \
	  echo "Set BANLIEUE_E2E_PROVIDER, BANLIEUE_E2E_BOOT_IMAGE, BANLIEUE_E2E_STORAGE_CLASS,"; \
	  echo "BANLIEUE_E2E_NETWORK_CLASS and BANLIEUE_E2E_STORAGE_DIR (see tests/e2e_vtpm.rs)."; \
	  exit 1; }
	cargo test -p banlieue-provider-cloud-hypervisor --test e2e_vtpm -- \
	  --ignored --nocapture --test-threads=1

ch-sealing-isolation-e2e: ## Cloud Hypervisor: a sealed member's disk does not unlock under another vTPM, and still does under its own (ON THE HOST, as root, never CI)
	@# Roadmap 18 invariant 2 (tests/e2e_sealing_isolation.rs module docs):
	@# the image needs the console probe stage named there. Builds as you;
	@# only the test binary runs through sudo, because it reads serial logs
	@# and copies a guest's disk into the image cache.
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" -a -n "$$BANLIEUE_E2E_STORAGE_DIR" -a -n "$$KUBECONFIG" || { \
	  echo "Set KUBECONFIG, BANLIEUE_E2E_PROVIDER, BANLIEUE_E2E_IMAGE, BANLIEUE_E2E_CLASS"; \
	  echo "and BANLIEUE_E2E_STORAGE_DIR (see tests/e2e_sealing_isolation.rs)."; \
	  exit 1; }
	CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="sudo --preserve-env=KUBECONFIG,BANLIEUE_E2E_PROVIDER,BANLIEUE_E2E_IMAGE,BANLIEUE_E2E_CLASS,BANLIEUE_E2E_STORAGE_DIR,BANLIEUE_E2E_NAMESPACE,BANLIEUE_E2E_RUN_ROOT" \
	  cargo test -p banlieue-provider-cloud-hypervisor --test e2e_sealing_isolation -- \
	  --ignored --nocapture --test-threads=1

libvirt-sealing-isolation-e2e: ## libvirt: a sealed member's disk does not unlock under another vTPM, and still does under its own (cluster + libvirt host, never CI)
	@# Roadmap 18 invariant 2 on libvirt (tests/e2e_sealing_isolation.rs
	@# module docs): the image needs the probe stage named there. Runs from
	@# anywhere that reaches the cluster and the host's libvirtd over TLS.
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_IMAGE" -a -n "$$BANLIEUE_E2E_CLASS" -a -n "$$LIBVIRT_HOST" -a -n "$$LIBVIRT_TLS_DIR" -a -n "$$KUBECONFIG" || { \
	  echo "Set KUBECONFIG, BANLIEUE_E2E_PROVIDER, BANLIEUE_E2E_IMAGE, BANLIEUE_E2E_CLASS,"; \
	  echo "LIBVIRT_HOST and LIBVIRT_TLS_DIR (see tests/e2e_sealing_isolation.rs)."; \
	  exit 1; }
	cargo test -p banlieue-provider-libvirt --test e2e_sealing_isolation -- \
	  --ignored --nocapture --test-threads=1

ch-deferred-e2e: ## Cloud Hypervisor: tpmEnabled Deferred install -> sealed, reported, installer ejected -> delete leaves nothing (ON THE HOST, as root, never CI)
	@# Creates a CloudHypervisorMachine directly (tests/e2e_deferred.rs
	@# module docs). Builds as you; only the test binary runs through sudo,
	@# because it reads the guest's disk and the provider's state.
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_INSTALLER" -a -n "$$BANLIEUE_E2E_STORAGE_CLASS" -a -n "$$BANLIEUE_E2E_NETWORK_CLASS" -a -n "$$BANLIEUE_E2E_STORAGE_DIR" -a -n "$$BANLIEUE_E2E_STATE_ROOT" -a -n "$$KUBECONFIG" || { \
	  echo "Set KUBECONFIG, BANLIEUE_E2E_PROVIDER, BANLIEUE_E2E_INSTALLER, BANLIEUE_E2E_STORAGE_CLASS,"; \
	  echo "BANLIEUE_E2E_NETWORK_CLASS, BANLIEUE_E2E_STORAGE_DIR and BANLIEUE_E2E_STATE_ROOT"; \
	  echo "(see tests/e2e_deferred.rs)."; \
	  exit 1; }
	CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="sudo --preserve-env=KUBECONFIG,BANLIEUE_E2E_PROVIDER,BANLIEUE_E2E_INSTALLER,BANLIEUE_E2E_STORAGE_CLASS,BANLIEUE_E2E_NETWORK_CLASS,BANLIEUE_E2E_STORAGE_DIR,BANLIEUE_E2E_STATE_ROOT,BANLIEUE_E2E_SSH_AUTHORIZED_KEY" \
	  cargo test -p banlieue-provider-cloud-hypervisor --test e2e_deferred -- \
	  --ignored --nocapture --test-threads=1

ch-restart-e2e: ## Cloud Hypervisor: restart the provider mid-provision, with a guest running, and mid-delete -> the guest is never disturbed (ON THE HOST, as root, never CI)
	@# Creates a CloudHypervisorMachine directly (tests/e2e_restart.rs module
	@# docs). Builds as you; only the test binary runs through sudo, because
	@# it restarts the provider's service.
	@test -n "$$BANLIEUE_E2E_PROVIDER" -a -n "$$BANLIEUE_E2E_PROVIDER_UNIT" -a -n "$$BANLIEUE_E2E_BOOT_IMAGE" -a -n "$$BANLIEUE_E2E_STORAGE_CLASS" -a -n "$$BANLIEUE_E2E_NETWORK_CLASS" -a -n "$$BANLIEUE_E2E_STORAGE_DIR" -a -n "$$BANLIEUE_E2E_RUN_ROOT" -a -n "$$KUBECONFIG" || { \
	  echo "Set KUBECONFIG, BANLIEUE_E2E_PROVIDER, BANLIEUE_E2E_PROVIDER_UNIT, BANLIEUE_E2E_BOOT_IMAGE,"; \
	  echo "BANLIEUE_E2E_STORAGE_CLASS, BANLIEUE_E2E_NETWORK_CLASS, BANLIEUE_E2E_STORAGE_DIR and"; \
	  echo "BANLIEUE_E2E_RUN_ROOT (see tests/e2e_restart.rs)."; \
	  exit 1; }
	CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="sudo --preserve-env=KUBECONFIG,BANLIEUE_E2E_PROVIDER,BANLIEUE_E2E_PROVIDER_UNIT,BANLIEUE_E2E_BOOT_IMAGE,BANLIEUE_E2E_STORAGE_CLASS,BANLIEUE_E2E_NETWORK_CLASS,BANLIEUE_E2E_STORAGE_DIR,BANLIEUE_E2E_RUN_ROOT,BANLIEUE_E2E_NAMESPACE" \
	  cargo test -p banlieue-provider-cloud-hypervisor --test e2e_restart -- \
	  --ignored --nocapture --test-threads=1

libvirt-e2e: ## Run the FULL image pipeline against a real cluster + libvirt host (LOCAL ONLY, never CI)
	@# Deliberately not wired into any GitHub workflow. It needs a real
	@# libvirt host AND a cluster with banlieue installed and a Ready
	@# Provider — neither of which CI has, and neither of which can be
	@# faked: the point of the suite is the seam between them.
	@#
	@# The kind-based suites cover the operator with no libvirt; the libvirt
	@# harness covers the protocol with no Kubernetes. Only this one covers
	@# VMImage -> OSArtifact -> PVC -> import Job -> volume on the host.
	@test -n "$$BANLIEUE_E2E_PROVIDER" || { \
	  echo "BANLIEUE_E2E_PROVIDER is unset. Example:"; \
	  echo "  export KUBECONFIG=~/dev/kubeconfig/homelab.yaml"; \
	  echo "  BANLIEUE_E2E_PROVIDER=<provider-name> \\"; \
	  echo "  LIBVIRT_HOST=bar.foo.io \\"; \
	  echo "  LIBVIRT_TLS_DIR=~/.config/banlieue/<host>/libvirt \\"; \
	  echo "    make libvirt-e2e"; \
	  echo ""; \
	  echo "LIBVIRT_HOST/LIBVIRT_TLS_DIR are optional: without them the suite"; \
	  echo "still asserts everything Kubernetes can see and skips only the"; \
	  echo "on-host volume check."; \
	  exit 1; }
	@echo "Running the full image pipeline against provider $$BANLIEUE_E2E_PROVIDER ..."
	@echo "  This builds a real disk image; expect several minutes."
	@echo "  Needs ~15Gi free on the build node: each run creates a ~10Gi"
	@echo "  artifacts PVC and the builder needs multi-GB scratch beside it."
	@echo "  Artifacts from previous runs persist until their VMImage is deleted."
	cargo test -p banlieue-provider-libvirt --test e2e_import_pipeline -- \
	  --ignored --nocapture --test-threads=1

provider-vsphere-run-local: ## Run the vSphere provider locally (point it at $$VSPHERE_ENDPOINT / vcsim)
	@echo "Running banlieue provider vsphere locally (KUBECONFIG=$$KUBECONFIG)..."
	@echo "  Provider CRs are read from your kube context;"
	@echo "  the actual vCenter endpoint comes from Provider.spec.connection.endpoint."
	@echo "  For vcsim: 'make vcsim-up' first, then create a Provider with endpoint=https://127.0.0.1:8989/sdk."
	RUST_LOG="$(RUST_LOG_VSPHERE)" \
	  cargo run -p banlieue --features vcsim -- provider vsphere --no-leader-elect

imagebuilder-run-local: crds ## Run banlieue-imagebuilder locally against your current kube-context (ADR-0010)
	@echo "Running banlieue imagebuilder locally (KUBECONFIG=$$KUBECONFIG)..."
	@echo "  OSArtifact CRs land in --build-namespace (default banlieue-imagebuild);"
	@echo "  make sure kairos-operator is installed and that namespace exists first"
	@echo "  (kubectl apply -f deploy/imagebuilder/namespace.yaml) -- it must NOT be"
	@echo "  banlieue-system, whose 'restricted' PodSecurity level rejects the"
	@echo "  privileged build pods kairos-operator creates."
	RUST_LOG="$(RUST_LOG)" cargo run -p banlieue -- imagebuilder --no-leader-elect

# ----- vcsim (govmomi vCenter simulator) ------------------------------------
#
# Local development against a fake vCenter. Uses the official vmware/vcsim
# container image; default credentials are user:pass on port 8989.

VCSIM_CONTAINER ?= banlieue-vcsim
VCSIM_PORT      ?= 8989
VCSIM_IMAGE     ?= vmware/vcsim:latest

vcsim-up: ## Start a local vcsim container on :$(VCSIM_PORT)
	@command -v docker >/dev/null 2>&1 || { echo "Error: docker not found"; exit 1; }
	@if docker ps -a --format '{{.Names}}' | grep -q "^$(VCSIM_CONTAINER)$$"; then \
	  echo "Container $(VCSIM_CONTAINER) already exists — starting..."; \
	  docker start $(VCSIM_CONTAINER); \
	else \
	  echo "Starting $(VCSIM_CONTAINER) from $(VCSIM_IMAGE) on :$(VCSIM_PORT)..."; \
	  docker run -d --name $(VCSIM_CONTAINER) -p $(VCSIM_PORT):8989 $(VCSIM_IMAGE); \
	fi
	@echo "✓ vcsim listening at https://127.0.0.1:$(VCSIM_PORT)/sdk (user: user / pass: pass)"

vcsim-down: ## Stop and remove the vcsim container
	@command -v docker >/dev/null 2>&1 || { echo "Error: docker not found"; exit 1; }
	@docker rm -f $(VCSIM_CONTAINER) 2>/dev/null && echo "✓ removed $(VCSIM_CONTAINER)" || true

vcsim-logs: ## Tail the vcsim container logs
	@docker logs -f $(VCSIM_CONTAINER)

# ----- Code Generation ------------------------------------------------------

crds: ## Generate CRD YAML files into $(CRD_OUT_DIR) (also refreshes the API reference)
	@cargo run --quiet -p banlieue-api --bin crdgen --features crdgen -- --out-dir $(CRD_OUT_DIR)
	@$(MAKE) --no-print-directory api-docs

api-docs: ## Generate the CRD API reference Markdown into $(API_DOCS_OUT)
	@cargo run --quiet -p banlieue-api --bin crddoc --features crdgen -- --out-file $(API_DOCS_OUT)

# ----- Cross-compile binaries (Linux targets for container builds) ---------
#
# We never compile inside the container. The Dockerfile expects a pre-built
# binary at binaries/<arch>/<binary>.
#
# Local dev on macOS arm64: `make kind-load` (BINARY defaults to `banlieue`)
# transparently cross-compiles to aarch64-unknown-linux-gnu using the GNU
# cross-toolchain installed via `brew install aarch64-unknown-linux-gnu`.

build-linux-amd64: ## Cross-compile $(BINARY) for linux/amd64
	@$(MAKE) _build-linux TRIPLE=x86_64-unknown-linux-gnu LINKER=x86_64-linux-gnu-gcc

build-linux-arm64: ## Cross-compile $(BINARY) for linux/arm64
	@$(MAKE) _build-linux TRIPLE=aarch64-unknown-linux-gnu LINKER=aarch64-linux-gnu-gcc

# Release binaries must not carry the build host's paths: rustc embeds source
# paths (panic locations), which on a workstation name the user's home
# directory. Applied to the release and Azure guest helper builds only, so dev
# builds keep their cache (a RUSTFLAGS change rebuilds every crate).
REMAP_RUSTFLAGS := --remap-path-prefix=$(HOME)/.cargo/registry/src=/cargo/registry \
	--remap-path-prefix=$(HOME)/.cargo/git/checkouts=/cargo/git \
	--remap-path-prefix=$(HOME)/.rustup=/rustup \
	--remap-path-prefix=$(CURDIR)=/src

# Internal: shared cross-compile body.
#
# Prefers a host-installed gcc cross-toolchain (homebrew macos-cross-toolchains
# on Darwin) over `cross`, and only falls back to `cross` when no linker is
# present. The order matters: `cross` builds inside a container, so it is much
# slower, and on Apple Silicon it tries to install a *host* rustup toolchain for
# the foreign arch — which rustup refuses outright, failing the build even
# though a perfectly good cross-linker is sitting on PATH.
.PHONY: _build-linux
_build-linux:
	@if command -v $$LINKER >/dev/null 2>&1 || [ "$$(uname -s)-$$(uname -m)" = "Linux-$${TRIPLE%%-*}" ]; then \
		echo "Building natively / via host gcc cross-toolchain for $$TRIPLE..."; \
		rustup target add $$TRIPLE >/dev/null 2>&1 || true; \
		if command -v $$LINKER >/dev/null 2>&1; then \
			TRIPLE_ENV=$$(echo $$TRIPLE | tr 'a-z-' 'A-Z_'); \
			TRIPLE_US=$$(echo $$TRIPLE | tr '-' '_'); \
			AR_TOOL=$${LINKER%-gcc}-ar; \
			env CARGO_TARGET_$${TRIPLE_ENV}_LINKER=$$LINKER \
				CC_$${TRIPLE_US}=$$LINKER \
				AR_$${TRIPLE_US}=$$AR_TOOL \
				RUSTFLAGS="$(RUSTFLAGS) $(REMAP_RUSTFLAGS)" cargo build --release --target $$TRIPLE -p $(BINARY); \
		else \
			RUSTFLAGS="$(RUSTFLAGS) $(REMAP_RUSTFLAGS)" cargo build --release --target $$TRIPLE -p $(BINARY); \
		fi; \
	elif command -v cross >/dev/null 2>&1; then \
		echo "No host cross-linker for $$TRIPLE; falling back to cross (container build)..."; \
		cross build --release --target $$TRIPLE -p $(BINARY); \
	else \
		echo "ERROR: neither a host gcc cross-toolchain nor 'cross' found for $$TRIPLE."; \
		echo "  On macOS: brew tap messense/macos-cross-toolchains && brew install $$TRIPLE"; \
		echo "  OR: cargo install cross"; \
		exit 1; \
	fi

prepare-binaries-linux-amd64: build-linux-amd64 ## Stage $(BINARY) at binaries/amd64/
	@mkdir -p binaries/amd64
	@cp target/x86_64-unknown-linux-gnu/release/$(BINARY) binaries/amd64/
	@echo "✓ binaries/amd64/$(BINARY) ready"

prepare-binaries-linux-arm64: build-linux-arm64 ## Stage $(BINARY) at binaries/arm64/
	@mkdir -p binaries/arm64
	@cp target/aarch64-unknown-linux-gnu/release/$(BINARY) binaries/arm64/
	@echo "✓ binaries/arm64/$(BINARY) ready"

# ----- Azure guest helper (ADR-0171) ----------------------------------------
#
# `banlieue-azure-guest` ships inside every Azure-bound Kairos image as a
# kairos-operator bundle: a FROM-scratch OCI image holding one static musl
# binary. Built for size with the workspace's `guest` profile. The image
# builder takes the published image by digest (--azure-guest-image).

AZURE_GUEST_TRIPLE ?= x86_64-unknown-linux-musl
AZURE_GUEST_IMAGE  ?= $(REGISTRY)$(if $(strip $(ORG)),/$(ORG),)/banlieue-azure-guest:$(IMAGE_TAG)
# Where cargo puts the helper: CARGO_TARGET_DIR when one is set (a shared build
# host), the workspace's target/ otherwise.
AZURE_GUEST_TARGET_DIR ?= $(or $(CARGO_TARGET_DIR),$(CURDIR)/target)
# The published image by digest, `<repository>@sha256:<64 hex>`: the release
# workflow passes the `docker-azure-guest` job's push (ADR-0171, amendment
# 2026-11-26). `azure-guest-release-ref` writes it to AZURE_GUEST_REF_FILE and
# appends it to the release notes ($(RELEASE_NOTES)), because the imagebuilder
# accepts the helper only by digest and a tag names no digest.
AZURE_GUEST_IMAGE_REF ?=
AZURE_GUEST_REF_FILE  ?= release/azure-guest-image.txt

.PHONY: azure-guest-binary azure-guest-image azure-guest-release-ref
azure-guest-binary: ## Build the static Azure guest helper and stage it at binaries/amd64/banlieue-azure-guest (ADR-0171)
	@rustup target add $(AZURE_GUEST_TRIPLE) >/dev/null 2>&1 || true
	RUSTFLAGS="$(RUSTFLAGS) $(REMAP_RUSTFLAGS)" cargo build -p banlieue-guest-azure --profile guest --target $(AZURE_GUEST_TRIPLE)
	@mkdir -p binaries/amd64
	@cp $(AZURE_GUEST_TARGET_DIR)/$(AZURE_GUEST_TRIPLE)/guest/banlieue-azure-guest binaries/amd64/
	@ls -l binaries/amd64/banlieue-azure-guest

azure-guest-image: azure-guest-binary ## Build the FROM-scratch bundle image $(AZURE_GUEST_IMAGE) (linux/amd64, loads to local docker)
	docker buildx build --platform linux/amd64 --load \
	  -f Dockerfile.azure-guest -t $(AZURE_GUEST_IMAGE) .

azure-guest-release-ref: ## Write AZURE_GUEST_IMAGE_REF (<repo>@sha256:<hex>) to $(AZURE_GUEST_REF_FILE) and the release notes (ADR-0171)
	@printf '%s\n' "$(AZURE_GUEST_IMAGE_REF)" | grep -Eq '^[^@[:space:]]+@sha256:[0-9a-f]{64}$$' || { \
	  echo "Set AZURE_GUEST_IMAGE_REF=<registry>/banlieue-azure-guest@sha256:<64 hex>"; exit 1; }
	@mkdir -p $(dir $(AZURE_GUEST_REF_FILE)) $(dir $(RELEASE_NOTES))
	@printf '%s\n' "$(AZURE_GUEST_IMAGE_REF)" > $(AZURE_GUEST_REF_FILE)
	@{ \
	  echo; \
	  echo "### Azure guest helper image (ADR-0171)"; \
	  echo; \
	  echo "Every image built for an \`azure\` source carries the \`banlieue-azure-guest\` bundle,"; \
	  echo "and the image builder takes it by digest only. This release's image, signed"; \
	  echo "with Cosign (keyless) by the release workflow:"; \
	  echo; \
	  echo '```sh'; \
	  echo "banlieue bootstrap imagebuilder --azure-guest-image $(AZURE_GUEST_IMAGE_REF)"; \
	  echo '```'; \
	  echo; \
	  echo "The same reference is the \`$(notdir $(AZURE_GUEST_REF_FILE))\` asset."; \
	} >> $(RELEASE_NOTES)
	@echo "✓ $(AZURE_GUEST_IMAGE_REF) -> $(AZURE_GUEST_REF_FILE), $(RELEASE_NOTES)"

# ----- EC2 guest helper (ADR-0175) ------------------------------------------
#
# `banlieue-ec2-guest` ships inside every EC2-bound Kairos image as a
# kairos-operator bundle, exactly as the Azure helper does: a FROM-scratch OCI
# image holding one static musl binary, built with the `guest` profile. The
# image builder takes the published image by digest (--ec2-guest-image).

# One build per architecture (ADR-0175, amendment 2026-12-03: Graviton):
# EC2_GUEST_ARCH=amd64 (default) or arm64. The helper has no C dependency, so
# the aarch64 build links with Rust's own rust-lld on an x86_64 host: no cross
# toolchain.
EC2_GUEST_ARCH ?= amd64
EC2_GUEST_TRIPLE_amd64 := x86_64-unknown-linux-musl
EC2_GUEST_TRIPLE_arm64 := aarch64-unknown-linux-musl
EC2_GUEST_TRIPLE ?= $(EC2_GUEST_TRIPLE_$(EC2_GUEST_ARCH))
EC2_GUEST_IMAGE  ?= $(REGISTRY)$(if $(strip $(ORG)),/$(ORG),)/banlieue-ec2-guest:$(IMAGE_TAG)
EC2_GUEST_TARGET_DIR ?= $(or $(CARGO_TARGET_DIR),$(CURDIR)/target)
# The published images by digest, `<repository>@sha256:<64 hex>`, one per
# architecture: the release workflow passes the two platform manifests of the
# `docker-ec2-guest` job's push (ADR-0175 Decision 3 and its 2026-12-03
# amendment). `ec2-guest-release-ref` writes them to EC2_GUEST_REF_FILE and
# EC2_GUEST_REF_FILE_ARM64 and appends them to the release notes, as
# azure-guest-release-ref does.
EC2_GUEST_IMAGE_REF ?=
EC2_GUEST_REF_FILE  ?= release/ec2-guest-image.txt
EC2_GUEST_IMAGE_REF_ARM64 ?=
EC2_GUEST_REF_FILE_ARM64  ?= release/ec2-guest-image-arm64.txt
# The multi-architecture index the job pushed, `<repository>@sha256:<hex>`,
# for ec2-guest-platform-refs, and the command that prints a manifest's raw
# JSON (CI has docker buildx; `crane manifest` works the same).
EC2_GUEST_INDEX_REF ?=
EC2_GUEST_MANIFEST_CMD ?= docker buildx imagetools inspect --raw

.PHONY: ec2-guest-binary ec2-guest-binaries ec2-guest-image ec2-guest-platform-refs ec2-guest-release-ref
ec2-guest-binary: ## Build the static EC2 guest helper for EC2_GUEST_ARCH (amd64|arm64), staged at binaries/<arch>/banlieue-ec2-guest (ADR-0175)
	@test -n "$(EC2_GUEST_TRIPLE)" || { echo "EC2_GUEST_ARCH must be amd64 or arm64, not '$(EC2_GUEST_ARCH)'"; exit 1; }
	@rustup target add $(EC2_GUEST_TRIPLE) >/dev/null 2>&1 || true
	CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
	  RUSTFLAGS="$(RUSTFLAGS) $(REMAP_RUSTFLAGS)" cargo build -p banlieue-guest-ec2 --profile guest --target $(EC2_GUEST_TRIPLE)
	@mkdir -p binaries/$(EC2_GUEST_ARCH)
	@cp $(EC2_GUEST_TARGET_DIR)/$(EC2_GUEST_TRIPLE)/guest/banlieue-ec2-guest binaries/$(EC2_GUEST_ARCH)/
	@ls -l binaries/$(EC2_GUEST_ARCH)/banlieue-ec2-guest

ec2-guest-binaries: ## Build the EC2 guest helper for both amd64 and arm64 (what Dockerfile.ec2-guest COPYs per platform)
	@$(MAKE) ec2-guest-binary EC2_GUEST_ARCH=amd64
	@$(MAKE) ec2-guest-binary EC2_GUEST_ARCH=arm64

ec2-guest-image: ec2-guest-binary ## Build the FROM-scratch bundle image $(EC2_GUEST_IMAGE) for linux/EC2_GUEST_ARCH (loads to local docker)
	docker buildx build --platform linux/$(EC2_GUEST_ARCH) --load \
	  -f Dockerfile.ec2-guest -t $(EC2_GUEST_IMAGE) .

ec2-guest-platform-refs: ## Print amd64=<repo>@sha256:<hex> and arm64=... for the platform manifests of EC2_GUEST_INDEX_REF (ADR-0175)
	@printf '%s\n' "$(EC2_GUEST_INDEX_REF)" | grep -Eq '^[^@[:space:]]+@sha256:[0-9a-f]{64}$$' || { \
	  echo "Set EC2_GUEST_INDEX_REF=<registry>/banlieue-ec2-guest@sha256:<64 hex>" >&2; exit 1; }
	@ref="$(EC2_GUEST_INDEX_REF)"; repo=$${ref%@*}; \
	raw=$$($(EC2_GUEST_MANIFEST_CMD) "$$ref"); \
	for arch in amd64 arm64; do \
	  d=$$(printf '%s' "$$raw" | jq -r --arg a "$$arch" \
	    '[.manifests[]? | select(.platform.os == "linux" and .platform.architecture == $$a)] | if length == 1 then .[0].digest else empty end'); \
	  printf '%s\n' "$$d" | grep -Eq '^sha256:[0-9a-f]{64}$$' || { \
	    echo "no single linux/$$arch manifest in $$ref" >&2; exit 1; }; \
	  echo "$$arch=$$repo@$$d"; \
	done

ec2-guest-release-ref: ## Write EC2_GUEST_IMAGE_REF and EC2_GUEST_IMAGE_REF_ARM64 (<repo>@sha256:<hex>) to their files and the release notes (ADR-0175)
	@for ref in "$(EC2_GUEST_IMAGE_REF)" "$(EC2_GUEST_IMAGE_REF_ARM64)"; do \
	  printf '%s\n' "$$ref" | grep -Eq '^[^@[:space:]]+@sha256:[0-9a-f]{64}$$' || { \
	    echo "Set EC2_GUEST_IMAGE_REF and EC2_GUEST_IMAGE_REF_ARM64=<registry>/banlieue-ec2-guest@sha256:<64 hex>"; exit 1; }; \
	done
	@mkdir -p $(dir $(EC2_GUEST_REF_FILE)) $(dir $(EC2_GUEST_REF_FILE_ARM64)) $(dir $(RELEASE_NOTES))
	@printf '%s\n' "$(EC2_GUEST_IMAGE_REF)" > $(EC2_GUEST_REF_FILE)
	@printf '%s\n' "$(EC2_GUEST_IMAGE_REF_ARM64)" > $(EC2_GUEST_REF_FILE_ARM64)
	@{ \
	  echo; \
	  echo "### EC2 guest helper image (ADR-0175)"; \
	  echo; \
	  echo "Every image built for an \`ec2\` source carries the \`banlieue-ec2-guest\` bundle"; \
	  echo "of its architecture, and the image builder takes each by digest only. This"; \
	  echo "release's images, signed with Cosign (keyless) by the release workflow:"; \
	  echo; \
	  echo '```sh'; \
	  echo "banlieue bootstrap imagebuilder \\"; \
	  echo "  --ec2-guest-image $(EC2_GUEST_IMAGE_REF) \\"; \
	  echo "  --ec2-guest-image-arm64 $(EC2_GUEST_IMAGE_REF_ARM64)"; \
	  echo '```'; \
	  echo; \
	  echo "The same references are the \`$(notdir $(EC2_GUEST_REF_FILE))\` and \`$(notdir $(EC2_GUEST_REF_FILE_ARM64))\` assets."; \
	} >> $(RELEASE_NOTES)
	@echo "✓ $(EC2_GUEST_IMAGE_REF), $(EC2_GUEST_IMAGE_REF_ARM64) -> $(EC2_GUEST_REF_FILE), $(EC2_GUEST_REF_FILE_ARM64), $(RELEASE_NOTES)"

# ----- Docker images --------------------------------------------------------

docker-build: ## Build distroless image for $(BINARY) (linux/amd64, loads to local docker)
	@$(MAKE) docker-build-amd64 BINARY=$(BINARY)

# Generic, single knob for both build and build+push, any arch, any registry.
#   make docker-image ARCH=amd64                       # --load to local docker
#   make docker-image ARCH=amd64 PUSH=true \           # build + push
#     REGISTRY=<registry> ORG= IMAGE_TAG=local-dev     # -> <registry>/banlieue:local-dev
# Cross-compiles + stages binaries/$(ARCH) first (the Dockerfile COPYs
# binaries/$(TARGETARCH)/$(BINARY)), then buildx-builds $(IMAGE_REF).
.PHONY: docker-image
docker-image: ## Generic $(ARCH) image build of $(IMAGE_REF); PUSH=true to push instead of --load
	@case "$(ARCH)" in \
	  amd64) $(MAKE) prepare-binaries-linux-amd64 BINARY=$(BINARY) ;; \
	  arm64) $(MAKE) prepare-binaries-linux-arm64 BINARY=$(BINARY) ;; \
	  *) echo "ERROR: unsupported ARCH=$(ARCH) (use amd64 or arm64)"; exit 1 ;; \
	esac
	@echo "Building $(IMAGE_REF) (linux/$(ARCH), $(if $(filter true,$(PUSH)),push,load))..."
	@metafile=$$(mktemp); \
	$(CONTAINER_TOOL) buildx build $(if $(filter true,$(PUSH)),--push,--load) \
		--platform=linux/$(ARCH) \
		-t $(IMAGE_REF) \
		--build-arg BINARY=$(BINARY) \
		--build-arg TARGETARCH=$(ARCH) \
		--build-arg VERSION="$(VERSION)" \
		--build-arg GIT_SHA="$(GIT_SHA)" \
		$(BASE_IMAGE_BUILD_ARG) \
		--metadata-file "$$metafile" \
		-f Dockerfile .; \
	rc=$$?; \
	digest=$$(python3 -c "import json; print(json.load(open('$$metafile')).get('containerimage.digest',''))" 2>/dev/null); \
	rm -f "$$metafile"; \
	[ $$rc -eq 0 ] || exit $$rc; \
	if [ -n "$$digest" ]; then \
	  echo "==> Pushed: $(IMAGE_NAME)@$$digest"; \
	else \
	  echo "==> Warning: buildx metadata had no containerimage.digest -- can't print the real pushed digest"; \
	fi

docker-build-amd64: prepare-binaries-linux-amd64 ## Build distroless image for $(BINARY) (linux/amd64)
	$(CONTAINER_TOOL) buildx build --load --platform=linux/amd64 \
		-t $(BINARY):$(IMAGE_TAG)-amd64 \
		--build-arg BINARY=$(BINARY) \
		--build-arg VERSION="$(VERSION)" \
		--build-arg GIT_SHA="$(GIT_SHA)" \
		$(BASE_IMAGE_BUILD_ARG) \
		-f Dockerfile .

docker-build-arm64: prepare-binaries-linux-arm64 ## Build distroless image for $(BINARY) (linux/arm64)
	$(CONTAINER_TOOL) buildx build --load --platform=linux/arm64 \
		-t $(BINARY):$(IMAGE_TAG)-arm64 \
		--build-arg BINARY=$(BINARY) \
		--build-arg VERSION="$(VERSION)" \
		--build-arg GIT_SHA="$(GIT_SHA)" \
		$(BASE_IMAGE_BUILD_ARG) \
		-f Dockerfile .

docker-build-chainguard: prepare-binaries-linux-amd64 ## Build Chainguard image for $(BINARY) (zero-CVE base)
	$(CONTAINER_TOOL) buildx build --load --platform=linux/amd64 \
		-t $(BINARY):$(IMAGE_TAG)-chainguard \
		--build-arg BINARY=$(BINARY) \
		--build-arg VERSION="$(VERSION)" \
		--build-arg GIT_SHA="$(GIT_SHA)" \
		$(CHAINGUARD_BASE_IMAGE_BUILD_ARG) \
		-f Dockerfile.chainguard .

docker-buildx: prepare-binaries-linux-amd64 ## Build and push distroless image to $(REGISTRY) (CI)
	$(CONTAINER_TOOL) buildx build --push --platform=linux/amd64 \
		-t $(REGISTRY)/$(ORG)/$(BINARY):$(IMAGE_TAG) \
		--build-arg BINARY=$(BINARY) \
		--build-arg VERSION="$(VERSION)" \
		--build-arg GIT_SHA="$(GIT_SHA)" \
		$(BASE_IMAGE_BUILD_ARG) \
		-f Dockerfile .

docker-buildx-chainguard: prepare-binaries-linux-amd64 ## Build and push Chainguard image to $(REGISTRY) (CI)
	$(CONTAINER_TOOL) buildx build --push --platform=linux/amd64 \
		-t $(REGISTRY)/$(ORG)/$(BINARY):$(IMAGE_TAG)-chainguard \
		--build-arg BINARY=$(BINARY) \
		--build-arg VERSION="$(VERSION)" \
		--build-arg GIT_SHA="$(GIT_SHA)" \
		$(CHAINGUARD_BASE_IMAGE_BUILD_ARG) \
		-f Dockerfile.chainguard .

docker-push: ## Push the locally-built $(BINARY) image
	$(CONTAINER_TOOL) push $(REGISTRY)/$(ORG)/$(BINARY):$(IMAGE_TAG)

# ----- Install banlieue onto the current kube-context ----------------------
#
# Cluster-agnostic wrapper around the documented `banlieue bootstrap operator`
# install (ADR-0013), for any real cluster (KUBECONFIG from the environment) —
# the on-prem analog of the kind-only `kind-bootstrap-install`. Pins the
# ProviderClass image to the $(ARCH) digest of $(REGISTRY)[/$(ORG)]/banlieue:$(VERSION)
# so a mutable tag still deploys a known, arch-correct image.
#
#   KUBECONFIG=~/.kube/config make bootstrap-operator \
#     REGISTRY=<registry> ORG= VERSION=local-dev ARCH=amd64
.PHONY: bootstrap-operator
bootstrap-operator: ## Install banlieue via `banlieue bootstrap operator` on $$KUBECONFIG (REGISTRY/ORG/VERSION/ARCH/NAMESPACE; pins the $(ARCH) digest)
	@reg="$(REGISTRY)$(if $(strip $(ORG)),/$(ORG),)"; img="$$reg/$(BINARY):$(VERSION)"; \
	 echo "Resolving linux/$(ARCH) digest for $$img ..."; \
	 digest=$$(crane digest --platform=linux/$(ARCH) "$$img") || { \
	   echo "ERROR: cannot resolve $$img — is it pushed for linux/$(ARCH)?"; exit 1; }; \
	 echo "  pinning $$img@$$digest"; \
	 cargo run -q -p $(BINARY) -- bootstrap operator \
	   --namespace $(NAMESPACE) --registry "$$reg" --version $(VERSION) \
	   --image-digest "$$digest"
	@kubectl -n $(NAMESPACE) rollout status deployment/banlieue-operator --timeout=180s
	@kubectl -n $(NAMESPACE) rollout status deployment/banlieue-controller --timeout=180s

# ----- Supply chain (SBOM / VEX) --------------------------------------------
# The release pipeline (signing, SLSA provenance, image scanning) lives in
# .github/workflows/build.yaml via actions; these targets cover the bits that
# are also useful locally and that CI shells out to (`make sbom`,
# `make vexctl-install`). See docs/adr/0006-release-and-supply-chain-pipeline.md.

sbom: ## Generate CycloneDX SBOM(s) for the workspace (*.cdx.json per crate)
	@command -v cargo-cyclonedx >/dev/null 2>&1 || cargo install cargo-cyclonedx --locked
	@cargo cyclonedx --format json
	@echo "✓ CycloneDX SBOM(s) generated"

vexctl-install: ## Install openvex/vexctl ($(VEXCTL_VERSION)) if not already present
	@if command -v vexctl >/dev/null 2>&1; then echo "vexctl already installed"; exit 0; fi; \
	if [ "$$(uname -s)" = "Darwin" ]; then \
		brew install vexctl; \
	else \
		arch=$$(uname -m); case "$$arch" in x86_64) arch=amd64 ;; aarch64|arm64) arch=arm64 ;; esac; \
		url="https://github.com/openvex/vexctl/releases/download/v$(VEXCTL_VERSION)/vexctl-linux-$$arch"; \
		echo "Downloading $$url"; \
		curl -fsSLo /tmp/vexctl "$$url"; \
		sudo install -m 0755 /tmp/vexctl /usr/local/bin/vexctl; \
		rm -f /tmp/vexctl; \
	fi; \
	vexctl version

grype-install: ## Install anchore/grype ($(GRYPE_VERSION)) if not already present
	@if command -v grype >/dev/null 2>&1; then echo "grype already installed"; grype version; exit 0; fi; \
	if [ "$$(uname -s)" = "Darwin" ]; then \
		brew install grype; \
	else \
		arch=$$(uname -m); case "$$arch" in x86_64) arch=amd64 ;; aarch64|arm64) arch=arm64 ;; esac; \
		url="https://github.com/anchore/grype/releases/download/v$(GRYPE_VERSION)/grype_$(GRYPE_VERSION)_linux_$$arch.tar.gz"; \
		echo "Downloading $$url"; \
		tmp=$$(mktemp -d); \
		curl -fsSLo "$$tmp/grype.tgz" "$$url"; \
		tar -xzf "$$tmp/grype.tgz" -C "$$tmp" grype; \
		sudo install -m 0755 "$$tmp/grype" /usr/local/bin/grype; \
		rm -rf "$$tmp"; \
	fi; \
	grype version

# Two scans of one image (the vulnerability DB is cached, so the second is
# quick). The first reports every finding to $(PRELAY_GRYPE_SARIF) for Code
# Scanning, unfixed ones included, and never fails. The second is the gate:
# --only-fixed, so a Debian finding with no fix (or marked won't-fix) is
# reported but does not block, and nobody is handed a gate they cannot pass.
# A curated statement in $(PRELAY_VEX_DIR)/ suppresses a finding in both.
grype-prelay: grype-install ## Gate: scan PRELAY_IMAGE_REF; fail on a fixed finding >= PRELAY_GRYPE_FAIL_ON (ADR-0113)
	@test -n "$(PRELAY_IMAGE_REF)" || { \
	  echo "Set PRELAY_IMAGE_REF=<registry>/banlieue-prelay@sha256:<digest>"; exit 1; }
	@vex_args=""; \
	for f in $(PRELAY_VEX_DIR)/*.json; do if [ -f "$$f" ]; then vex_args="$$vex_args --vex $$f"; fi; done; \
	echo "── Report: every finding -> $(PRELAY_GRYPE_SARIF) ──"; \
	grype "$(PRELAY_IMAGE_REF)" $$vex_args --output sarif --file "$(PRELAY_GRYPE_SARIF)"; \
	echo "── Gate: fixed findings at or above $(PRELAY_GRYPE_FAIL_ON) ──"; \
	grype "$(PRELAY_IMAGE_REF)" $$vex_args --only-fixed --fail-on "$(PRELAY_GRYPE_FAIL_ON)" --output table

# The cache key for Dockerfile.prelay's apt layer (its APT_REFRESH build arg):
# the UTC date, so the layer is rebuilt once a day and takes Debian's security
# fixes. Printed as `day=YYYY-MM-DD` for $GITHUB_OUTPUT. Locally:
#   docker build -f Dockerfile.prelay --build-arg "APT_REFRESH=$$(date -u +%F)" .
prelay-apt-refresh-key: ## Print day=<UTC date>, Dockerfile.prelay's daily apt cache key (ADR-0113)
	@echo "day=$$(date -u +%F)"

vex-validate: vexctl-install ## Validate that every .vex/*.json (and .vex/prelay/*.json) parses and merges
	@vexctl merge --id "https://banlieue/local/validate" --author "local" .vex/*.json > /dev/null
	@set -- $(wildcard $(PRELAY_VEX_DIR)/*.json); \
	if [ $$# -gt 0 ]; then vexctl merge --id "https://banlieue/local/validate-prelay" --author "local" "$$@" > /dev/null; fi
	@echo "✓ all .vex/*.json and $(PRELAY_VEX_DIR)/*.json parsed successfully"

vex-assemble: vexctl-install ## Merge .vex/*.json into one OpenVEX document on stdout
	@vexctl merge \
		--id "https://banlieue/local/assemble" \
		--author "$$(git config user.email 2>/dev/null || echo local)" \
		.vex/*.json

vex-auto-presence: ## Run auto-vex-presence locally ($(GRYPE_JSON) + $(SBOM_FILES) required)
	@if [ ! -f "$(GRYPE_JSON)" ]; then echo "ERROR: $(GRYPE_JSON) not found (run grype --output json --file $(GRYPE_JSON))"; exit 1; fi
	@if [ -z "$(SBOM_FILES)" ]; then echo "ERROR: no SBOMs found (target/release/*.cdx.json or docker-sbom-*.json)"; exit 1; fi
	@cargo run --quiet -p banlieue-vex --bin auto-vex-presence -- \
		--grype-json "$(GRYPE_JSON)" \
		$(foreach s,$(SBOM_FILES),--sbom "$(s)") \
		--vex-dir .vex \
		--product-purl "$(PRODUCT_PURL)" \
		--id "https://banlieue/local/auto-presence" \
		--author auto-vex-presence \
		--output vex.auto-presence.json
	@echo "✓ wrote vex.auto-presence.json"

vex-auto-reachability: ## Run auto-vex-reachability locally ($(GRYPE_JSON) + $(RELEASE_BINARY) required)
	@if [ ! -f "$(GRYPE_JSON)" ]; then echo "ERROR: $(GRYPE_JSON) not found"; exit 1; fi
	@if [ ! -f "$(RELEASE_BINARY)" ]; then echo "ERROR: $(RELEASE_BINARY) not found (cargo build --release -p banlieue)"; exit 1; fi
	@if [ "$$(uname -s)" = "Darwin" ]; then \
		nm -gU "$(RELEASE_BINARY)" > /tmp/avr-symbols.txt 2>/dev/null || \
			nm -D --undefined-only "$(RELEASE_BINARY)" > /tmp/avr-symbols.txt; \
	else \
		nm -D --undefined-only "$(RELEASE_BINARY)" > /tmp/avr-symbols.txt; \
	fi
	@cargo run --quiet -p banlieue-vex --bin auto-vex-reachability -- \
		--grype-json "$(GRYPE_JSON)" \
		--binary-symbols /tmp/avr-symbols.txt \
		--affected-functions "$(AFFECTED_FUNCTIONS)" \
		--vex-dir .vex \
		--product-purl "$(PRODUCT_PURL)" \
		--id "https://banlieue/local/auto-reachability" \
		--author auto-vex-reachability \
		--output vex.auto-reachability.json
	@rm -f /tmp/avr-symbols.txt
	@echo "✓ wrote vex.auto-reachability.json"

# ----- clusterctl packaging (ADR-0096) ---------------------------------------
#
# banlieue is ONE clusterctl InfrastructureProvider, `banlieue`. Its
# components file is exactly what `banlieue bootstrap operator` installs,
# rendered with `--dry-run`: one install definition (ADR-0013), no second
# copy to drift. Every release attaches it, with config/clusterctl/metadata.yaml.

# Workspace version, read from the root Cargo.toml `[workspace.package]`.
WORKSPACE_VERSION := $(shell awk -F'"' '/^\[workspace\.package\]/ { p = 1; next } /^\[/ { p = 0 } p && /^version *=/ { print $$2; exit }' Cargo.toml)

# Files `set-version` rewrites; `set-version-test` points them at a scratch copy.
VERSION_FILE ?= Cargo.toml
VERSION_LOCK ?= Cargo.lock

# Three-dot range on purpose: the two-dot form also tests its end pattern on
# the header line, which itself starts with `[`, so the range closed at once
# and the edit silently changed nothing (v0.4.1 shipped reporting 0.4.0).
#
# The lockfile records each workspace crate's version too. The el8 build used
# to vendor with `--locked`: a tag with no release commit (v0.7.1) moved
# Cargo.toml alone, and that build refused the stale lockfile, so the release
# shipped no binaries. It no longer passes `--locked`, but a release still
# ships a lockfile that names its own version. A workspace crate is a lockfile package with no
# `source`; each one at the old version moves with Cargo.toml. No cargo, so
# it runs before a job installs a toolchain, or in one that installs none.
.PHONY: set-version
set-version: ## Set [workspace.package] version in VERSION_FILE, and the workspace crates in VERSION_LOCK, to VERSION; fails if either does not then say so
	@test -n "$(VERSION)" || { echo "set VERSION, e.g. make set-version VERSION=1.2.3"; exit 1; }
	@old=$$(awk -F'"' '/^\[workspace\.package\]/ { p = 1; next } /^\[/ { p = 0 } p && /^version *=/ { print $$2; exit }' $(VERSION_FILE)); \
	  test -n "$$old" || { echo "$(VERSION_FILE): no [workspace.package] version"; exit 1; }; \
	  perl -i -pe 's/^version = ".*"/version = "$(VERSION)"/ if /^\[workspace\.package\]/ ... /^\[/' $(VERSION_FILE); \
	  got=$$(awk -F'"' '/^\[workspace\.package\]/ { p = 1; next } /^\[/ { p = 0 } p && /^version *=/ { print $$2; exit }' $(VERSION_FILE)); \
	  if [ "$$got" != "$(VERSION)" ]; then echo "$(VERSION_FILE): workspace version is '$$got', expected '$(VERSION)'"; exit 1; fi; \
	  echo "$(VERSION_FILE): workspace version $(VERSION)"; \
	  if [ ! -f "$(VERSION_LOCK)" ]; then echo "$(VERSION_LOCK): missing"; exit 1; fi; \
	  OLD="$$old" NEW="$(VERSION)" perl -00 -i -pe 'if (/^\[\[package\]\]/m && !/^source = /m) { s/^version = "\Q$$ENV{OLD}\E"$$/version = "$$ENV{NEW}"/m }' $(VERSION_LOCK); \
	  stale=$$(OLD="$$old" NEW="$(VERSION)" perl -00 -ne '$$n++ if /^\[\[package\]\]/m && !/^source = /m && /^version = "\Q$$ENV{OLD}\E"$$/m && $$ENV{OLD} ne $$ENV{NEW}; END { print $$n + 0 }' $(VERSION_LOCK)); \
	  moved=$$(NEW="$(VERSION)" perl -00 -ne '$$n++ if /^\[\[package\]\]/m && !/^source = /m && /^version = "\Q$$ENV{NEW}\E"$$/m; END { print $$n + 0 }' $(VERSION_LOCK)); \
	  if [ "$$stale" != "0" ] || [ "$$moved" = "0" ]; then echo "$(VERSION_LOCK): $$moved workspace crates at $(VERSION), $$stale still at $$old"; exit 1; fi; \
	  echo "$(VERSION_LOCK): $$moved workspace crates at $(VERSION)"

# The --locked check runs --offline, so it reads only crates already in the
# registry. --filter-platform keeps it to the host's dependencies: unfiltered,
# cargo metadata also needs every other target's (combine, under jni, is
# Android only), which a Linux test job never downloads, and the check failed
# whenever a Cargo.lock change missed the CI cache.
.PHONY: set-version-test
set-version-test: ## Prove set-version moves the workspace version, and only it, in Cargo.toml and Cargo.lock, and that cargo then accepts the lockfile with --locked
	@tmp=$$(mktemp -d); trap 'rm -rf "$$tmp"' EXIT; \
	  git ls-files -z -- Cargo.toml Cargo.lock crates | tar --null -T - -cf - | tar -xf - -C "$$tmp"; \
	  ws=$$(perl -00 -ne '$$n++ if /^\[\[package\]\]/m && !/^source = /m; END { print $$n + 0 }' Cargo.lock); \
	  $(MAKE) --no-print-directory set-version VERSION=0.0.0-set-version-test VERSION_FILE="$$tmp/Cargo.toml" VERSION_LOCK="$$tmp/Cargo.lock" || exit 1; \
	  changed=$$(diff Cargo.toml "$$tmp/Cargo.toml" | grep -c '^>'); \
	  if [ "$$changed" != "1" ]; then echo "set-version changed $$changed lines of Cargo.toml, expected exactly 1"; exit 1; fi; \
	  lock=$$(diff Cargo.lock "$$tmp/Cargo.lock" | grep '^>'); \
	  lockn=$$(printf '%s\n' "$$lock" | grep -c .); \
	  if [ "$$lockn" != "$$ws" ]; then echo "set-version changed $$lockn lines of Cargo.lock, expected $$ws (one per workspace crate)"; exit 1; fi; \
	  if printf '%s\n' "$$lock" | grep -v '^> version = "0.0.0-set-version-test"$$' | grep -q .; then echo "set-version changed a Cargo.lock line other than a workspace crate version:"; printf '%s\n' "$$lock" | grep -v 'set-version-test'; exit 1; fi; \
	  if ! command -v cargo >/dev/null; then echo "set-version-test: cargo not found, cannot check the lockfile with --locked"; exit 1; fi; \
	  host=$$(rustc -vV | sed -n 's/^host: //p'); \
	  cargo metadata --locked --offline --filter-platform "$$host" --format-version 1 --manifest-path "$$tmp/Cargo.toml" >/dev/null || { echo "cargo refused the rewritten Cargo.lock with --locked"; exit 1; }; \
	  $(MAKE) --no-print-directory set-version VERSION=0.0.0-set-version-test VERSION_FILE="$$tmp/Cargo.toml" VERSION_LOCK="$$tmp/Cargo.lock" >/dev/null || { echo "set-version is not idempotent"; exit 1; }; \
	  echo "set-version-test: ok ($$ws workspace crates)"

# Cargo.toml moves only on a minor or major release (release prep bumps it to
# X.Y.0); a patch release is a tag alone, and CI stamps the tag's version into
# everything it ships. `set-version` above covers the binaries and the crate.
# These two cover the rest: the image tags in the deploy/ tarball attached to
# the release, and the pinned version on the docs page for banlieue-api.
#
# STAMP_DEPLOY_DIR: every `image: ghcr.io/firestoned/banlieue...:vX.Y.Z` line
# under it takes the new version, whatever version it said before (a suffix
# such as `-distroless` is kept). Comment lines are left alone. Fails on a
# banlieue image pinned by digest (the digest would name the old image), and
# unless at least one image line moved and none is left at another version.
#
# STAMP_DOCS: each occurrence of the workspace version (Cargo.toml) in these
# pages becomes the new one. Fails if a page no longer names the workspace
# version, so a page that drifted is caught rather than silently skipped.
STAMP_DEPLOY_DIR ?= deploy
STAMP_DOCS ?= docs/src/developer/rust-api-crate.md

.PHONY: stamp-manifests
stamp-manifests: ## Stamp VERSION into every banlieue image tag under STAMP_DEPLOY_DIR (release CI; patch releases leave deploy/ at the workspace version)
	@test -n "$(VERSION)" || { echo "set VERSION, e.g. make stamp-manifests VERSION=1.2.3"; exit 1; }
	@printf '%s' "$(VERSION)" | grep -q -E '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$$' || { echo "VERSION '$(VERSION)' is not X.Y.Z[-pre]"; exit 1; }
	@files=$$(find $(STAMP_DEPLOY_DIR) -type f \( -name '*.yaml' -o -name '*.yml' \) | sort); \
	  test -n "$$files" || { echo "$(STAMP_DEPLOY_DIR): no YAML files"; exit 1; }; \
	  pinned=$$(grep -H -n -E '^[[:space:]]*-?[[:space:]]*image:[[:space:]]*"?ghcr\.io/firestoned/banlieue[a-z0-9-]*:[^[:space:]]*@sha256:' $$files || true); \
	  if [ -n "$$pinned" ]; then echo "$(STAMP_DEPLOY_DIR): banlieue images pinned by digest cannot be re-tagged:"; echo "$$pinned"; exit 1; fi; \
	  NEW="$(VERSION)" perl -i -pe 's{^(\s*-?\s*image:\s*"?ghcr\.io/firestoned/banlieue[a-z0-9-]*:v)\d+\.\d+\.\d+(?:-(?!distroless)[0-9A-Za-z.]+)*}{$${1}$$ENV{NEW}}' $$files; \
	  moved=$$(grep -h -E '^[[:space:]]*-?[[:space:]]*image:[[:space:]]*"?ghcr\.io/firestoned/banlieue[a-z0-9-]*:v' $$files | grep -c -F ":v$(VERSION)" || true); \
	  stale=$$(grep -h -E '^[[:space:]]*-?[[:space:]]*image:[[:space:]]*"?ghcr\.io/firestoned/banlieue[a-z0-9-]*:v[0-9]' $$files | grep -v -F ":v$(VERSION)" || true); \
	  if [ -n "$$stale" ]; then echo "$(STAMP_DEPLOY_DIR): image lines not at v$(VERSION):"; echo "$$stale"; exit 1; fi; \
	  if [ "$$moved" = "0" ]; then echo "$(STAMP_DEPLOY_DIR): no banlieue image line found"; exit 1; fi; \
	  echo "$(STAMP_DEPLOY_DIR): $$moved banlieue image lines at v$(VERSION)"

.PHONY: stamp-docs
stamp-docs: ## Replace the workspace version with VERSION in STAMP_DOCS (release docs build)
	@test -n "$(VERSION)" || { echo "set VERSION, e.g. make stamp-docs VERSION=1.2.3"; exit 1; }
	@printf '%s' "$(VERSION)" | grep -q -E '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$$' || { echo "VERSION '$(VERSION)' is not X.Y.Z[-pre]"; exit 1; }
	@old=$$(awk -F'"' '/^\[workspace\.package\]/ { p = 1; next } /^\[/ { p = 0 } p && /^version *=/ { print $$2; exit }' $(VERSION_FILE)); \
	  test -n "$$old" || { echo "$(VERSION_FILE): no [workspace.package] version"; exit 1; }; \
	  for f in $(STAMP_DOCS); do \
	    if [ "$$old" = "$(VERSION)" ]; then echo "$$f: already at $(VERSION)"; continue; fi; \
	    grep -q -F "$$old" "$$f" || { echo "$$f: does not name the workspace version $$old; bring it back in step at release prep"; exit 1; }; \
	    OLD="$$old" NEW="$(VERSION)" perl -i -pe 's/(?<![0-9.])\Q$$ENV{OLD}\E(?![0-9])/$$ENV{NEW}/g' "$$f"; \
	    if grep -q -E "(^|[^0-9.])$$(printf '%s' "$$old" | sed 's/\./\\./g')([^0-9]|$$)" "$$f"; then echo "$$f: still names $$old"; exit 1; fi; \
	    echo "$$f: $$old -> $(VERSION)"; \
	  done

# Runs both stamps on scratch copies: only banlieue image lines and docs
# version strings change, a second run changes nothing, and a stale page fails.
.PHONY: stamp-version-test
stamp-version-test: ## Prove stamp-manifests and stamp-docs change only what they should, and are idempotent
	@tmp=$$(mktemp -d); trap 'rm -rf "$$tmp"' EXIT; \
	  git ls-files -z -- $(STAMP_DEPLOY_DIR) $(STAMP_DOCS) Cargo.toml | tar --null -T - -cf - | tar -xf - -C "$$tmp"; \
	  v=0.0.0-stamp-test; \
	  $(MAKE) --no-print-directory stamp-manifests VERSION=$$v STAMP_DEPLOY_DIR="$$tmp/$(STAMP_DEPLOY_DIR)" || exit 1; \
	  imgs=$$(grep -r -h -E '^[[:space:]]*-?[[:space:]]*image:[[:space:]]*"?ghcr\.io/firestoned/banlieue[a-z0-9-]*:v[0-9]' $(STAMP_DEPLOY_DIR) | grep -c . || true); \
	  diff=$$(diff -r $(STAMP_DEPLOY_DIR) "$$tmp/$(STAMP_DEPLOY_DIR)" | grep '^>' || true); \
	  n=$$(printf '%s\n' "$$diff" | grep -c . || true); \
	  if [ "$$n" != "$$imgs" ]; then echo "stamp-manifests changed $$n lines, expected $$imgs (one per banlieue image line)"; exit 1; fi; \
	  if printf '%s\n' "$$diff" | grep -v -F ":v$$v" | grep -q .; then echo "stamp-manifests changed a line other than an image tag:"; printf '%s\n' "$$diff" | grep -v -F ":v$$v"; exit 1; fi; \
	  cp -R "$$tmp/$(STAMP_DEPLOY_DIR)" "$$tmp/again"; \
	  $(MAKE) --no-print-directory stamp-manifests VERSION=$$v STAMP_DEPLOY_DIR="$$tmp/$(STAMP_DEPLOY_DIR)" >/dev/null || { echo "stamp-manifests is not idempotent"; exit 1; }; \
	  diff -r -q "$$tmp/again" "$$tmp/$(STAMP_DEPLOY_DIR)" >/dev/null || { echo "stamp-manifests changed files on a second run"; exit 1; }; \
	  docs=""; for f in $(STAMP_DOCS); do docs="$$docs $$tmp/$$f"; done; \
	  $(MAKE) --no-print-directory stamp-docs VERSION=$$v VERSION_FILE="$$tmp/Cargo.toml" STAMP_DOCS="$$docs" || exit 1; \
	  for f in $(STAMP_DOCS); do \
	    if diff "$$f" "$$tmp/$$f" | grep '^>' | grep -v -F "$$v" | grep -q .; then echo "stamp-docs changed a line without the new version in $$f"; exit 1; fi; \
	  done; \
	  if $(MAKE) --no-print-directory stamp-docs VERSION=9.9.9 VERSION_FILE="$$tmp/Cargo.toml" STAMP_DOCS="$$docs" >/dev/null 2>&1; then echo "stamp-docs accepted a page that no longer names the workspace version"; exit 1; fi; \
	  if $(MAKE) --no-print-directory stamp-manifests 'VERSION=1.2.3;x' STAMP_DEPLOY_DIR="$$tmp/again" >/dev/null 2>&1; then echo "stamp-manifests accepted a malformed VERSION"; exit 1; fi; \
	  echo "stamp-version-test: ok ($$imgs image lines, $(words $(STAMP_DOCS)) docs pages)"

# The one crate published to crates.io (ADR-0100), and the Kubernetes version
# its packaged copy is built against. A library must not enable a k8s-openapi
# version feature, so the isolated build `cargo package` runs needs the
# version from the environment instead. Keep it equal to the version
# k8s-openapi's `latest` feature selects in the workspace dependency.
PUBLISHED_CRATE ?= banlieue-api
K8S_OPENAPI_PACKAGE_VERSION ?= 1.37
CRATES_IO_API ?= https://crates.io/api/v1
CRATES_IO_USER_AGENT ?= banlieue-release (https://github.com/firestoned/banlieue)

.PHONY: crate-package
crate-package: ## Package banlieue-api and build the packaged copy alone, as a crates.io consumer gets it (ADR-0100)
	@K8S_OPENAPI_ENABLED_VERSION=$(K8S_OPENAPI_PACKAGE_VERSION) \
	  cargo package -p $(PUBLISHED_CRATE) --allow-dirty

.PHONY: crate-published
crate-published: ## Print true/false: is $(PUBLISHED_CRATE) VERSION (default: the workspace version) already on crates.io?
	@version="$${VERSION:-$(WORKSPACE_VERSION)}"; \
	  code=$$(curl -sS -o /dev/null -w '%{http_code}' -A "$(CRATES_IO_USER_AGENT)" \
	    "$(CRATES_IO_API)/crates/$(PUBLISHED_CRATE)/$$version") || exit 1; \
	  case "$$code" in \
	    200) echo true ;; \
	    404) echo false ;; \
	    *) echo "crates.io answered HTTP $$code for $(PUBLISHED_CRATE) $$version" >&2; exit 1 ;; \
	  esac

# Release the components describe: the version directory clusterctl reads.
# Follows RELEASE_TAG (below), which the release workflow sets to the tag.
CLUSTERCTL_RELEASE_TAG ?= $(RELEASE_TAG)

# Image tag baked into the components. A release uses its own tag, so the
# file needs no clusterctl variables. The CAPI e2e overrides it.
CLUSTERCTL_IMAGE_TAG ?= $(CLUSTERCTL_RELEASE_TAG)

# Where `clusterctl-components` writes infrastructure-components.yaml and
# metadata.yaml.
CLUSTERCTL_OUT_DIR ?= $(CURDIR)/target/clusterctl/release

# Pinned Cluster API release, for both the clusterctl CLI and the providers
# the contract e2e installs. v1.14.x serves the v1beta2 contract banlieue
# implements (ADR-0005). v1beta2 behaviour is still settling upstream, so a
# bump is a deliberate change, re-verified with `make kind-e2e-capi`.
CAPI_VERSION ?= v1.14.3

# SHA-256 of the clusterctl binaries for $(CAPI_VERSION), as published on the
# GitHub release. Upstream ships no checksum file, so they are pinned here.
CLUSTERCTL_SHA256_linux_amd64  := e56f397f55c6fdde6ee8c0fead4fb21270a50e05111180bf68c8ae6c82dfd917
CLUSTERCTL_SHA256_linux_arm64  := eea3a3ecc64ae155c57eea35378d833285a92cb549c3298a18765bc40a7a3f7b
CLUSTERCTL_SHA256_darwin_amd64 := decec263200ff5790593fcff64a0f9d42799410b91b1e23c86ec1437607bb1fd
CLUSTERCTL_SHA256_darwin_arm64 := 5915523f13949884d29d5254445b8d294ba314b5dacb3e8eff9e42f1c9d2e684

# clusterctl lives under target/ (versioned name), never in a system path:
# the e2e depends on this exact release, not on whatever is on PATH.
TOOLS_BIN_DIR ?= $(CURDIR)/target/tools
CLUSTERCTL    ?= $(TOOLS_BIN_DIR)/clusterctl-$(CAPI_VERSION)

clusterctl-components: ## Render infrastructure-components.yaml + metadata.yaml into $(CLUSTERCTL_OUT_DIR)
	@mkdir -p $(CLUSTERCTL_OUT_DIR)
	@echo "Rendering clusterctl components for $(CLUSTERCTL_RELEASE_TAG) (image tag $(CLUSTERCTL_IMAGE_TAG))..."
	@cargo run -q -p banlieue -- bootstrap operator \
	  --namespace $(NAMESPACE) --version $(CLUSTERCTL_IMAGE_TAG) $(RELEASE_DIGEST_FLAG) --dry-run \
	  > $(CLUSTERCTL_OUT_DIR)/bootstrap-dry-run.yaml
	@# clusterctl runs every components file through envsubst, which reads
	@# `$$NAME` and `$${NAME}` as variables. The CRD descriptions quote
	@# ADR-0024's user-data placeholders (`$${VM_NAME}`, ...) and clusterctl
	@# would refuse to install without values for them. `$$$$` is envsubst's
	@# escape for a literal `$$`, so doubling every one makes the file
	@# variable-free and clusterctl hands the apiserver the original text.
	@sed -e 's/\$$/$$$$/g' $(CLUSTERCTL_OUT_DIR)/bootstrap-dry-run.yaml \
	  > $(CLUSTERCTL_OUT_DIR)/infrastructure-components.yaml
	@# The escape must be lossless: undoing it gives back the dry-run exactly.
	@sed -e 's/\$$\$$/$$/g' $(CLUSTERCTL_OUT_DIR)/infrastructure-components.yaml \
	  | cmp -s - $(CLUSTERCTL_OUT_DIR)/bootstrap-dry-run.yaml \
	  || { echo "ERROR: escaping for clusterctl is not lossless"; exit 1; }
	@rm -f $(CLUSTERCTL_OUT_DIR)/bootstrap-dry-run.yaml
	@cp config/clusterctl/metadata.yaml $(CLUSTERCTL_OUT_DIR)/metadata.yaml
	@echo "✓ wrote $(CLUSTERCTL_OUT_DIR)/{infrastructure-components,metadata}.yaml"

# ----- Release manifests (single-file kubectl assets) ------------------------
#
# Attached to every GitHub Release beside deploy-manifests.tar.gz and the
# clusterctl files, so an install is one `kubectl apply -f <url>`:
#
#   install.yaml             `banlieue bootstrap operator --dry-run`, unescaped
#   crds.yaml                every CRD in $(CRD_OUT_DIR), for GitOps that owns CRDs separately
#   admission-policies.yaml  every policy in deploy/admission/ (opt-in, edit before applying)
#   network-policies.yaml    every policy in deploy/network-policies/ (opt-in)
#
# `release-manifests` also renders the clusterctl files into the same directory,
# so CI uploads one directory.
#
# RELEASE_TAG falls back to the workspace version even when set but empty, so
# a non-release CI run (no tag) still renders a coherent set.
RELEASE_TAG := $(or $(RELEASE_TAG),v$(WORKSPACE_VERSION))
RELEASE_MANIFESTS_DIR ?= $(CURDIR)/target/release-manifests
RELEASE_DOWNLOAD_URL := https://github.com/firestoned/banlieue/releases/download/$(RELEASE_TAG)

# Multi-arch digest of the release image (ADR-0103). Set, it pins every banlieue
# image in install.yaml and the clusterctl components with `--image-digest`.
# The release workflow passes the docker job's digest and sets
# RELEASE_REQUIRE_DIGEST=true, so a release can never ship unpinned manifests.
RELEASE_IMAGE_DIGEST ?=
RELEASE_REQUIRE_DIGEST ?= false
RELEASE_DIGEST_FLAG = $(if $(strip $(RELEASE_IMAGE_DIGEST)),--image-digest $(strip $(RELEASE_IMAGE_DIGEST)))

# $(call release-header,<title>,<file>): the comment block every asset opens with.
define release-header
	echo "# Copyright (c) 2026 Erick Bourgeois, banlieue"; \
	echo "# SPDX-License-Identifier: Apache-2.0"; \
	echo "#"; \
	echo "# banlieue $(RELEASE_TAG): $(1)"; \
	echo "# Source: $(RELEASE_DOWNLOAD_URL)/$(2)"; \
	echo "#"; \
	echo "# Generated by 'make $(basename $(2))-yaml RELEASE_TAG=$(RELEASE_TAG)'"
endef

# $(call release-concat,<files>): each file as its own YAML document stream,
# separated by `---`. awk also terminates a file missing its final newline.
release-concat = awk 'FNR == 1 { print "---" } { print }' $(1)

release-manifests: release-digest-check install-yaml crds-yaml admission-policies-yaml network-policies-yaml ## Render every release manifest (single-file YAMLs + clusterctl components) into $(RELEASE_MANIFESTS_DIR)
	@$(MAKE) --no-print-directory clusterctl-components CLUSTERCTL_OUT_DIR=$(RELEASE_MANIFESTS_DIR)
	@echo "✓ release manifests for $(RELEASE_TAG) in $(RELEASE_MANIFESTS_DIR)"

.PHONY: release-digest-check
release-digest-check: ## Fail when RELEASE_REQUIRE_DIGEST=true and RELEASE_IMAGE_DIGEST is empty (ADR-0103)
	@if [ "$(RELEASE_REQUIRE_DIGEST)" = "true" ] && [ -z "$(strip $(RELEASE_IMAGE_DIGEST))" ]; then \
	  echo "ERROR: RELEASE_IMAGE_DIGEST is empty: a release must pin its image by digest."; \
	  echo "       The image is built and pushed first; pass its multi-arch digest."; \
	  exit 1; \
	fi

install-yaml: release-digest-check ## Render install.yaml (bootstrap operator --dry-run for $(RELEASE_TAG)) into $(RELEASE_MANIFESTS_DIR)
	@mkdir -p $(RELEASE_MANIFESTS_DIR)
	@cargo run -q -p banlieue -- bootstrap operator \
	  --namespace $(NAMESPACE) --version $(RELEASE_TAG) $(RELEASE_DIGEST_FLAG) --dry-run \
	  > $(RELEASE_MANIFESTS_DIR)/install.body.yaml
	@{ \
	  $(call release-header,single-file install (CRDs + operator + ProviderClasses),install.yaml); \
	  echo "#"; \
	  echo "# Same objects as 'banlieue bootstrap operator $(strip --version $(RELEASE_TAG) $(RELEASE_DIGEST_FLAG))'."; \
	  echo "# Images: $(if $(strip $(RELEASE_IMAGE_DIGEST)),pinned by digest (the tag beside it documents intent),referenced by tag only)."; \
	  echo "# It also carries ProviderClass objects, so establish the CRDs first (crds.yaml):"; \
	  echo "#   kubectl apply --server-side -f $(RELEASE_DOWNLOAD_URL)/crds.yaml"; \
	  echo "#   kubectl wait --for=condition=Established --timeout=60s -f $(RELEASE_DOWNLOAD_URL)/crds.yaml"; \
	  echo "#   kubectl apply --server-side -f $(RELEASE_DOWNLOAD_URL)/install.yaml"; \
	  cat $(RELEASE_MANIFESTS_DIR)/install.body.yaml; \
	} > $(RELEASE_MANIFESTS_DIR)/install.yaml
	@rm -f $(RELEASE_MANIFESTS_DIR)/install.body.yaml
	@echo "✓ wrote $(RELEASE_MANIFESTS_DIR)/install.yaml"

crds-yaml: ## Concatenate $(CRD_OUT_DIR)/*.yaml into crds.yaml in $(RELEASE_MANIFESTS_DIR)
	@mkdir -p $(RELEASE_MANIFESTS_DIR)
	@{ \
	  $(call release-header,every CustomResourceDefinition,crds.yaml); \
	  echo "#"; \
	  echo "# Also inside install.yaml. Apply this first (and wait for Established) so the"; \
	  echo "# ProviderClass objects in install.yaml resolve, or alone when GitOps owns CRDs."; \
	  echo "#   kubectl apply --server-side -f $(RELEASE_DOWNLOAD_URL)/crds.yaml"; \
	  $(call release-concat,$(sort $(wildcard $(CRD_OUT_DIR)/*.yaml))); \
	} > $(RELEASE_MANIFESTS_DIR)/crds.yaml
	@echo "✓ wrote $(RELEASE_MANIFESTS_DIR)/crds.yaml"

admission-policies-yaml: ## Concatenate deploy/admission/*.yaml into admission-policies.yaml in $(RELEASE_MANIFESTS_DIR)
	@mkdir -p $(RELEASE_MANIFESTS_DIR)
	@{ \
	  $(call release-header,every admission policy in deploy/admission/,admission-policies.yaml); \
	  echo "#"; \
	  echo "# Opt-in. Kubernetes 1.30+; banlieue-virtualmachine-created-by is a"; \
	  echo "# MutatingAdmissionPolicy and needs 1.36+ (delete it on an older cluster)."; \
	  echo "#"; \
	  echo "# EDIT BEFORE APPLYING. Two parameter ConfigMaps ship placeholder values:"; \
	  echo "#   banlieue-claim-subject-policy        'issuers' must name your OIDC issuers,"; \
	  echo "#                                         or every VirtualMachineClaim is denied;"; \
	  echo "#   banlieue-vmimage-allowed-registries  'registries' is a convenience default."; \
	  echo "# See deploy/admission/README.md in deploy-manifests.tar.gz."; \
	  echo "#   curl -fsSLO $(RELEASE_DOWNLOAD_URL)/admission-policies.yaml"; \
	  echo "#   \$$EDITOR admission-policies.yaml && kubectl apply -f admission-policies.yaml"; \
	  $(call release-concat,$(sort $(wildcard deploy/admission/*.yaml))); \
	} > $(RELEASE_MANIFESTS_DIR)/admission-policies.yaml
	@echo "✓ wrote $(RELEASE_MANIFESTS_DIR)/admission-policies.yaml"

network-policies-yaml: ## Concatenate deploy/network-policies/*.yaml into network-policies.yaml in $(RELEASE_MANIFESTS_DIR)
	@mkdir -p $(RELEASE_MANIFESTS_DIR)
	@{ \
	  $(call release-header,every NetworkPolicy in deploy/network-policies/ (ADR-0094),network-policies.yaml); \
	  echo "#"; \
	  echo "# Opt-in: a wrong egress rule breaks banlieue without an obvious error."; \
	  echo "# Read deploy/network-policies/README.md (in deploy-manifests.tar.gz) first."; \
	  echo "# The policies carry no namespace: apply to every namespace running banlieue pods."; \
	  echo "#   kubectl apply -n $(NAMESPACE) -f $(RELEASE_DOWNLOAD_URL)/network-policies.yaml"; \
	  echo "#   kubectl apply -n banlieue-imagebuild -f $(RELEASE_DOWNLOAD_URL)/network-policies.yaml"; \
	  $(call release-concat,$(sort $(wildcard deploy/network-policies/*.yaml))); \
	} > $(RELEASE_MANIFESTS_DIR)/network-policies.yaml
	@echo "✓ wrote $(RELEASE_MANIFESTS_DIR)/network-policies.yaml"

clusterctl-install: ## Install clusterctl $(CAPI_VERSION) into $(TOOLS_BIN_DIR) (checksum-verified)
	@if [ -x "$(CLUSTERCTL)" ]; then echo "✓ clusterctl $(CAPI_VERSION) present: $(CLUSTERCTL)"; exit 0; fi; \
	OS=$$(uname -s | tr '[:upper:]' '[:lower:]'); \
	ARCH=$$(uname -m); \
	case "$$ARCH" in x86_64) ARCH=amd64 ;; aarch64|arm64) ARCH=arm64 ;; esac; \
	case "$$OS-$$ARCH" in \
	  linux-amd64)  EXPECTED=$(CLUSTERCTL_SHA256_linux_amd64) ;; \
	  linux-arm64)  EXPECTED=$(CLUSTERCTL_SHA256_linux_arm64) ;; \
	  darwin-amd64) EXPECTED=$(CLUSTERCTL_SHA256_darwin_amd64) ;; \
	  darwin-arm64) EXPECTED=$(CLUSTERCTL_SHA256_darwin_arm64) ;; \
	  *) echo "ERROR: no pinned clusterctl checksum for $$OS-$$ARCH"; exit 1 ;; \
	esac; \
	mkdir -p $(TOOLS_BIN_DIR); \
	URL="https://github.com/kubernetes-sigs/cluster-api/releases/download/$(CAPI_VERSION)/clusterctl-$$OS-$$ARCH"; \
	echo "Downloading $$URL"; \
	curl -sSLf -o $(CLUSTERCTL).download "$$URL"; \
	if command -v sha256sum >/dev/null 2>&1; then \
	  ACTUAL=$$(sha256sum $(CLUSTERCTL).download | awk '{print $$1}'); \
	else \
	  ACTUAL=$$(shasum -a 256 $(CLUSTERCTL).download | awk '{print $$1}'); \
	fi; \
	if [ "$$EXPECTED" != "$$ACTUAL" ]; then \
	  rm -f $(CLUSTERCTL).download; echo "ERROR: clusterctl checksum mismatch"; exit 1; \
	fi; \
	chmod +x $(CLUSTERCTL).download; \
	mv $(CLUSTERCTL).download $(CLUSTERCTL); \
	echo "✓ clusterctl $(CAPI_VERSION) installed: $(CLUSTERCTL)"

# ----- kind (local Kubernetes) ---------------------------------------------

kind-install: ## Install kind CLI if missing
	@if command -v kind >/dev/null 2>&1; then \
		echo "✓ kind already installed: $$(kind version)"; \
	else \
		echo "Installing kind v$(KIND_VERSION)..."; \
		OS=$$(uname -s | tr '[:upper:]' '[:lower:]'); \
		ARCH=$$(uname -m); \
		case "$$ARCH" in x86_64) ARCH=amd64 ;; aarch64|arm64) ARCH=arm64 ;; esac; \
		BIN="kind-$${OS}-$${ARCH}"; \
		BASE_URL="https://github.com/kubernetes-sigs/kind/releases/download/v$(KIND_VERSION)"; \
		curl -sSLf -o /tmp/$$BIN "$$BASE_URL/$$BIN"; \
		curl -sSLf -o /tmp/$$BIN.sha256sum "$$BASE_URL/$$BIN.sha256sum"; \
		cd /tmp && \
			EXPECTED=$$(awk '{print $$1}' $$BIN.sha256sum) && \
			if command -v sha256sum >/dev/null 2>&1; then \
				ACTUAL=$$(sha256sum $$BIN | awk '{print $$1}'); \
			else \
				ACTUAL=$$(shasum -a 256 $$BIN | awk '{print $$1}'); \
			fi && \
			if [ "$$EXPECTED" != "$$ACTUAL" ]; then \
				echo "ERROR: kind checksum mismatch"; exit 1; \
			fi; \
		chmod +x /tmp/$$BIN; \
		sudo mv /tmp/$$BIN /usr/local/bin/kind; \
		rm -f /tmp/$$BIN.sha256sum; \
		echo "✓ kind v$(KIND_VERSION) installed"; \
	fi
	@command -v kubectl >/dev/null 2>&1 || { echo "ERROR: kubectl not found on PATH"; exit 1; }

kind-create: kind-install ## Create local kind cluster
	@if kind get clusters 2>/dev/null | grep -qx $(KIND_CLUSTER_NAME); then \
		echo "✓ kind cluster '$(KIND_CLUSTER_NAME)' already exists"; \
	else \
		echo "Creating kind cluster '$(KIND_CLUSTER_NAME)'..."; \
		KUBECONFIG=$(KIND_KUBECONFIG) kind create cluster --name $(KIND_CLUSTER_NAME) --image $(KIND_NODE_IMAGE) --config deploy/kind/cluster.yaml --wait 120s; \
	fi
	@# Always refresh: the cluster may predate this file, or have been created
	@# by a run that wrote the context somewhere else entirely.
	@kind get kubeconfig --name $(KIND_CLUSTER_NAME) > $(KIND_KUBECONFIG)
	@$(KIND_KUBECTL) cluster-info

kind-delete: ## Delete the local kind cluster
	@if kind get clusters 2>/dev/null | grep -qx $(KIND_CLUSTER_NAME); then \
		kind delete cluster --name $(KIND_CLUSTER_NAME); \
	else \
		echo "✓ no cluster named '$(KIND_CLUSTER_NAME)' — nothing to delete"; \
	fi

kind-down: kind-delete ## Alias for kind-delete

kind-deploy-crds: kind-create crds ## Apply CRDs + create $(NAMESPACE) on the kind cluster (creates cluster if missing)
	$(KIND_KUBECTL) apply -f $(CRD_OUT_DIR)/
	$(KIND_KUBECTL) apply -f deploy/controller/namespace.yaml

# ----- API server install check ----------------------------------------------
#
# The API server checks things no unit test can: structural schema rules and,
# above all, the estimated cost of every CEL rule (`x-kubernetes-validations`
# and ValidatingAdmissionPolicy expressions). A rule over a string with no
# `maxLength` can exceed the per-rule budget and get the whole CRD refused;
# ADR-0176's OpenBao rules did, and every e2e job failed at install. This
# applies the checked-in CRDs, then the admission policies, to a throwaway kind
# cluster on $(KIND_NODE_IMAGE) (the oldest Kubernetes the e2e pins), with no
# build, and always deletes the cluster.
APISERVER_CHECK_CLUSTER ?= banlieue-apiserver-check

kind-apiserver-check: ## Apply deploy/crds and deploy/admission to a throwaway kind cluster (schema and CEL cost checks); no build
	@set -e; rc=0; \
	$(MAKE) --no-print-directory kind-apiserver-check-apply KIND_CLUSTER_NAME=$(APISERVER_CHECK_CLUSTER) || rc=$$?; \
	$(MAKE) --no-print-directory kind-delete KIND_CLUSTER_NAME=$(APISERVER_CHECK_CLUSTER) || true; \
	rm -f $(CURDIR)/.kind-kubeconfig-$(APISERVER_CHECK_CLUSTER); \
	if [ $$rc -ne 0 ]; then echo "::error::the API server refused a CRD or an admission policy (see above)"; fi; \
	exit $$rc

kind-apiserver-check-apply: kind-create
	$(KIND_KUBECTL) apply --server-side --field-manager=banlieue-apiserver-check -f $(CRD_OUT_DIR)/
	$(KIND_KUBECTL) wait --for condition=established --timeout=60s crd --all
	@# Some policies carry a namespaced parameter object in $(NAMESPACE).
	$(KIND_KUBECTL) apply --server-side --field-manager=banlieue-apiserver-check -f deploy/controller/namespace.yaml
	@# Per file, so a refusal names its file. A MutatingAdmissionPolicy file
	@# needs Kubernetes 1.36+ (deploy/admission/README.md); on an older server
	@# it is skipped, by name, only when MutatingAdmissionPolicy v1 is not
	@# served. CI runs this on the oldest and the newest pinned Kubernetes.
	@set -e; \
	if $(KIND_KUBECTL) get --raw /apis/admissionregistration.k8s.io/v1 | grep -q '"mutatingadmissionpolicies"'; then map=1; else map=0; fi; \
	for f in deploy/admission/*.yaml; do \
	  if [ $$map -eq 0 ] && grep -q '^kind: MutatingAdmissionPolicy$$' $$f; then \
	    echo "skipped $$f: MutatingAdmissionPolicy v1 is not served here (Kubernetes 1.36+)"; continue; \
	  fi; \
	  $(KIND_KUBECTL) apply --server-side --field-manager=banlieue-apiserver-check -f $$f >/dev/null; \
	  echo "accepted $$f"; \
	done
	@echo "✓ the API server accepted every CRD in $(CRD_OUT_DIR) and every policy it serves in deploy/admission"

kind-load: kind-create ## Cross-compile $(BINARY) and load the image into the kind cluster (creates cluster if missing)
	@HOST_ARCH=$$(uname -m); \
		case "$$HOST_ARCH" in \
			arm64|aarch64) TRIPLE=aarch64-unknown-linux-gnu; ARCH=arm64; LINKER=aarch64-linux-gnu-gcc ;; \
			x86_64|amd64)  TRIPLE=x86_64-unknown-linux-gnu;  ARCH=amd64; LINKER=x86_64-linux-gnu-gcc ;; \
			*) echo "ERROR: unsupported host arch: $$HOST_ARCH"; exit 1 ;; \
		esac; \
		echo "Cross-compiling $(BINARY) for $$TRIPLE..."; \
		if ! command -v $$LINKER >/dev/null 2>&1 && [ "$$(uname -s)" != "Linux" ]; then \
			echo "ERROR: cross-toolchain '$$LINKER' not found."; \
			echo "  macOS: brew tap messense/macos-cross-toolchains && brew install $$TRIPLE"; \
			echo "  (rustls/aws-lc-rs cross-compiles with the gcc cross-toolchain: no OpenSSL, no 'cross' needed.)"; \
			exit 1; \
		fi; \
		rustup target add $$TRIPLE >/dev/null 2>&1 || true; \
		if command -v $$LINKER >/dev/null 2>&1; then \
			TRIPLE_ENV=$$(echo $$TRIPLE | tr 'a-z-' 'A-Z_'); \
			TRIPLE_US=$$(echo $$TRIPLE | tr '-' '_'); \
			AR_TOOL=$${LINKER%-gcc}-ar; \
			env CARGO_TARGET_$${TRIPLE_ENV}_LINKER=$$LINKER \
				CC_$${TRIPLE_US}=$$LINKER \
				AR_$${TRIPLE_US}=$$AR_TOOL \
				RUSTFLAGS="$(RUSTFLAGS) $(REMAP_RUSTFLAGS)" cargo build --release --target $$TRIPLE -p $(BINARY); \
		else \
			RUSTFLAGS="$(RUSTFLAGS) $(REMAP_RUSTFLAGS)" cargo build --release --target $$TRIPLE -p $(BINARY); \
		fi; \
		mkdir -p binaries/$$ARCH; \
		cp target/$$TRIPLE/release/$(BINARY) binaries/$$ARCH/; \
		echo "Building image $(KIND_IMAGE) (linux/$$ARCH)..."; \
		$(CONTAINER_TOOL) build \
			--build-arg BINARY=$(BINARY) \
			--build-arg TARGETARCH=$$ARCH \
			--build-arg VERSION="$(VERSION)" \
			--build-arg GIT_SHA="$(GIT_SHA)" \
			$(BASE_IMAGE_BUILD_ARG) \
			-t $(KIND_IMAGE) -f Dockerfile .; \
		echo "Loading $(KIND_IMAGE) into kind cluster '$(KIND_CLUSTER_NAME)'..."; \
		kind load docker-image $(KIND_IMAGE) --name $(KIND_CLUSTER_NAME)

kind-deploy-controller: kind-deploy-crds kind-load ## Deploy banlieue-controller to kind (log level: RUST_LOG=debug,kube=debug make kind-deploy-controller)
	@echo "Applying namespace + RBAC..."
	@$(KIND_KUBECTL) apply -f deploy/controller/namespace.yaml
	@for i in 1 2 3 4 5 6 7 8 9 10; do \
		if $(KIND_KUBECTL) get namespace $(NAMESPACE) >/dev/null 2>&1; then \
			break; \
		fi; \
		echo "  waiting for namespace $(NAMESPACE) ($$i/10)..."; sleep 1; \
	done
	@$(KIND_KUBECTL) apply -R -f deploy/controller/
	@echo "Overriding controller image to $(KIND_IMAGE) (locally built)..."
	@$(KIND_KUBECTL) -n $(NAMESPACE) set image \
		deployment/banlieue-controller controller=$(KIND_IMAGE)
	@echo "Setting RUST_LOG=$(RUST_LOG) (env overrides the ConfigMap; CLI: RUST_LOG=debug,kube=debug make kind-deploy-controller)..."
	@$(KIND_KUBECTL) -n $(NAMESPACE) set env \
		deployment/banlieue-controller RUST_LOG="$(RUST_LOG)"
	@$(KIND_KUBECTL) -n $(NAMESPACE) rollout status \
		deployment/banlieue-controller --timeout=180s

kind-deploy-operator: kind-deploy-crds kind-load ## Deploy banlieue-operator to kind (log level: RUST_LOG=debug,kube=debug make kind-deploy-operator)
	@echo "Applying namespace + RBAC..."
	@$(KIND_KUBECTL) apply -f deploy/controller/namespace.yaml
	@for i in 1 2 3 4 5 6 7 8 9 10; do \
		if $(KIND_KUBECTL) get namespace $(NAMESPACE) >/dev/null 2>&1; then \
			break; \
		fi; \
		echo "  waiting for namespace $(NAMESPACE) ($$i/10)..."; sleep 1; \
	done
	@$(KIND_KUBECTL) apply -R -f deploy/operator/
	@# The shared per-backend ClusterRole the operator BINDS to each per-instance
	@# ServiceAccount. The operator cannot create it (minting the permissions it
	@# hands out is the escalation path ADR-0012 refuses), and `bootstrap
	@# operator` installs it in the real flow — so a manual deploy must too, or
	@# every ClusterRoleBinding points at a role that does not exist.
	@echo "Applying shared provider ClusterRole(s)..."
	@for cr in deploy/provider-*/rbac/clusterrole.yaml; do \
	  [ -e "$$cr" ] || continue; \
	  $(KIND_KUBECTL) apply -f "$$cr"; \
	done
	@echo "Overriding operator image to $(KIND_IMAGE) (locally built)..."
	@$(KIND_KUBECTL) -n $(NAMESPACE) set image \
		deployment/banlieue-operator operator=$(KIND_IMAGE)
	@echo "Setting RUST_LOG=$(RUST_LOG) (env overrides the ConfigMap; CLI: RUST_LOG=debug,kube=debug make kind-deploy-operator)..."
	@$(KIND_KUBECTL) -n $(NAMESPACE) set env \
		deployment/banlieue-operator RUST_LOG="$(RUST_LOG)"
	@$(KIND_KUBECTL) -n $(NAMESPACE) rollout status \
		deployment/banlieue-operator --timeout=180s
	@echo ""
	@echo "✓ banlieue-operator is running. Apply a Provider CR and it will create"
	@echo "  that backend's Deployment, ServiceAccount, Role, RoleBinding and"
	@echo "  ClusterRoleBinding (ADR-0003). A ProviderClass must exist first:"
	@echo "    kubectl apply -f examples/10-providerclass-vsphere.yaml"
	@echo ""

operator-run-local: crds ## Run banlieue-operator locally against your current kube-context
	RUST_LOG=$(RUST_LOG) cargo run -p banlieue -- operator --no-leader-elect

kind-deploy-provider-vsphere: kind-deploy-crds kind-load ## Deploy banlieue-provider-vsphere to kind (log level: RUST_LOG=debug,kube=debug make kind-deploy-provider-vsphere)
	@echo "Applying namespace + RBAC + manifests..."
	@$(KIND_KUBECTL) apply -f deploy/controller/namespace.yaml
	@for i in 1 2 3 4 5 6 7 8 9 10; do \
		if $(KIND_KUBECTL) get namespace $(NAMESPACE) >/dev/null 2>&1; then \
			break; \
		fi; \
		echo "  waiting for namespace $(NAMESPACE) ($$i/10)..."; sleep 1; \
	done
	@$(KIND_KUBECTL) apply -R -f deploy/provider-vsphere/
	@echo "Overriding provider image to $(KIND_IMAGE) (locally built)..."
	@$(KIND_KUBECTL) -n $(NAMESPACE) set image \
		deployment/banlieue-provider-vsphere provider=$(KIND_IMAGE)
	@echo "Setting RUST_LOG=$(RUST_LOG_VSPHERE) (env overrides the ConfigMap; CLI: RUST_LOG=debug,kube=debug make kind-deploy-provider-vsphere)..."
	@$(KIND_KUBECTL) -n $(NAMESPACE) set env \
		deployment/banlieue-provider-vsphere RUST_LOG="$(RUST_LOG_VSPHERE)"
	@$(KIND_KUBECTL) -n $(NAMESPACE) rollout status \
		deployment/banlieue-provider-vsphere --timeout=180s

# ----- e2e (ADR-0014) --------------------------------------------------------
#
# The suites assert the OPERATOR's contract — Provider CR in, workload objects
# out — against a real API server. They deliberately do NOT wait for the spawned
# provider pod to become Ready: its Provider points at `vcenter.invalid`, so the
# pod is expected to stay NotReady. See the tests' module docs before editing.
#
# The e2e is SPLIT into independent suites, one `kind-e2e-<name>` target each,
# so CI can run them as parallel jobs on their own clusters and a local run can
# re-run just the one that broke. `make kind-e2e` runs them all in sequence on
# one cluster.
#
#   kind-e2e-bootstrap           what `banlieue bootstrap operator` installed
#   kind-e2e-dry-run             `bootstrap --dry-run` output the apiserver accepts
#   kind-e2e-escape-hatch        `bootstrap provider <backend>` standalone install
#   kind-e2e-workload            Provider -> workload: shape, RBAC, owners, GC
#   kind-e2e-pause               spec.paused on a Provider and on a ProviderClass
#   kind-e2e-workload-namespace  the cross-namespace workloadNamespace override
#   kind-e2e-class               class swaps prune, class edits roll

# A kubeconfig scoped to the kind cluster, so the suite never depends on (or
# mutates) whatever context you happen to have selected. Gitignored.
KIND_KUBECONFIG = $(CURDIR)/.kind-kubeconfig-$(KIND_CLUSTER_NAME)

# Every kind-targeting kubectl goes through this. Passing --kubeconfig
# explicitly (not just --context) is what makes the kind workflow independent
# of whichever context you have selected: without it, `kubectl --context
# kind-...` resolves against $KUBECONFIG, which fails outright when that file
# has no such context — and, worse, `kind create cluster` would have written
# the context INTO your selected kubeconfig, mutating (say) a homelab config
# as a side effect of running the local e2e.
KIND_KUBECTL = kubectl --kubeconfig $(KIND_KUBECONFIG) --context kind-$(KIND_CLUSTER_NAME)

# Backends the e2e expects `bootstrap operator` to have seeded: each must be
# in the features the binary was built with (crates/banlieue COMPILED_BACKENDS,
# the default features here). A subset check: the suite asserts each listed
# backend got its ClusterRole and ProviderClass, and runs no provider pod, so
# the cloud backends need no account to be listed.
E2E_BACKENDS ?= vsphere,libvirt,azure,ec2

# Backend used to exercise the `bootstrap provider <backend>` escape hatch.
E2E_ESCAPE_BACKEND ?= vsphere

kind-kubeconfig: kind-create ## Write a kind-scoped kubeconfig to $(KIND_KUBECONFIG)
	@kind get kubeconfig --name $(KIND_CLUSTER_NAME) > $(KIND_KUBECONFIG)
	@echo "✓ wrote $(KIND_KUBECONFIG)"

# How the operator is installed before a reconcile-contract suite runs.
#
#   bootstrap — `banlieue bootstrap operator`, the path ADR-0013 documents and
#               the one CI must exercise. The two install paths drift silently:
#               bug-110 (bootstrap never installing the shared per-backend
#               ClusterRole) was invisible to the manifest path.
#   manifests — `kubectl apply -R -f deploy/operator/`, the GitOps path. Skips
#               the `banlieue` CLI build, so it is the faster local loop:
#               `E2E_INSTALL=manifests make kind-e2e-workload`.
#
# The bootstrap-specific suites (kind-e2e-bootstrap / -dry-run / -escape-hatch)
# ignore this and always install via bootstrap — asserting that installer's
# output is the whole point of them.
E2E_INSTALL ?= bootstrap

kind-e2e-install: ## Install the operator into kind via $(E2E_INSTALL) (bootstrap | manifests)
	@case "$(E2E_INSTALL)" in \
	  bootstrap) $(MAKE) kind-bootstrap-install ;; \
	  manifests) $(MAKE) kind-deploy-operator kind-kubeconfig ;; \
	  *) echo "E2E_INSTALL must be 'bootstrap' or 'manifests', got '$(E2E_INSTALL)'"; exit 1 ;; \
	esac

# Run one operator e2e test binary. $(1) is its name under
# crates/banlieue-operator/tests/. Every suite runs identically — same
# kubeconfig, same side-loaded image, serially — so the only thing a suite
# target supplies is which binary.
define run-e2e-suite
	@echo "Running $(1) against kind-$(KIND_CLUSTER_NAME)..."
	@KUBECONFIG=$(KIND_KUBECONFIG) \
	 BANLIEUE_E2E_IMAGE=$(KIND_IMAGE) \
	 cargo test -p banlieue-operator --test $(1) -- \
	   --ignored --nocapture --test-threads=1
	@echo "✓ $(1) passed"
endef

kind-e2e-workload: kind-e2e-install ## e2e: Provider -> workload shape, RBAC, ownership, status, GC
	$(call run-e2e-suite,e2e_provider_workload)

kind-e2e-pause: kind-e2e-install ## e2e: spec.paused on a Provider and on a ProviderClass
	$(call run-e2e-suite,e2e_provider_pause)

kind-e2e-workload-namespace: kind-e2e-install ## e2e: the cross-namespace workloadNamespace override
	$(call run-e2e-suite,e2e_workload_namespace)

kind-e2e-class: kind-e2e-install ## e2e: ProviderClass swaps prune, ProviderClass edits roll
	$(call run-e2e-suite,e2e_provider_class)

# Every suite. CI runs one per job (`make kind-e2e-ci E2E_SUITE=<name>`), each
# on its own cluster; this list is both the local all-in-one run and the single
# place CI's job matrix is derived from.
E2E_SUITES = bootstrap dry-run escape-hatch workload pause workload-namespace class

kind-e2e: ## Run every operator e2e suite, in sequence, against one kind cluster
	@# Invoked from the recipe rather than as prerequisites: these share one
	@# cluster and must not be parallelised by `make -j`.
	@set -e; for suite in $(E2E_SUITES); do $(MAKE) kind-e2e-$$suite; done
	@echo ""
	@echo "✓ all e2e suites passed ($(E2E_SUITES))"

# Label the e2e suites put on their namespace so the operator serves it (ADR-0131).
# Must match `E2E_TENANT_LABEL` in crates/banlieue-operator/tests/e2e_common/mod.rs.
E2E_TENANT_SELECTOR ?= banlieue.io/tenant=true

kind-bootstrap-install: kind-load kind-kubeconfig ## Install banlieue into kind via `banlieue bootstrap operator` (the documented path)
	@echo "Installing via 'banlieue bootstrap operator' (ADR-0013)..."
	@# `--version local-dev` resolves to $(KIND_IMAGE), which kind-load already
	@# side-loaded, so the pods never pull. This exercises the SAME install path
	@# a real user runs — unlike `kind-deploy-operator`, which applies deploy/
	@# manifests directly and therefore cannot catch bootstrap-only defects.
	@# The operator serves only its own namespace unless selected (ADR-0131),
	@# and the e2e's Providers live in `banlieue-e2e`, which the suites label.
	@KUBECONFIG=$(KIND_KUBECONFIG) cargo run -q -p banlieue -- \
	  bootstrap operator --namespace $(NAMESPACE) --version local-dev \
	  --watch-namespace-selector $(E2E_TENANT_SELECTOR)
	@kubectl --kubeconfig $(KIND_KUBECONFIG) -n $(NAMESPACE) rollout status \
	  deployment/banlieue-operator --timeout=180s

kind-e2e-bootstrap: kind-bootstrap-install ## e2e: assert what `banlieue bootstrap operator` installed
	@# Always the bootstrap path, whatever E2E_INSTALL says — this suite exists
	@# to assert that installer's output.
	@echo "Verifying the bootstrap install..."
	@KUBECONFIG=$(KIND_KUBECONFIG) \
	 BANLIEUE_E2E_NAMESPACE=$(NAMESPACE) \
	 BANLIEUE_E2E_BACKENDS=$(E2E_BACKENDS) \
	 cargo test -p banlieue-operator --test e2e_bootstrap_install -- \
	   --ignored --nocapture --test-threads=1
	@echo "✓ e2e_bootstrap_install passed"

kind-e2e-dry-run: kind-bootstrap-install ## e2e: `bootstrap --dry-run` output the apiserver accepts
	@# ADR-0013 sells --dry-run as the GitOps path, so its output has to be
	@# genuinely applyable. `--dry-run=server` runs full schema validation and
	@# admission WITHOUT persisting anything, which catches a malformed manifest
	@# that `--dry-run=client` would happily accept.
	@#
	@# That is also why this needs an INSTALLED cluster, not a bare one: since
	@# nothing is persisted, the Namespace and CRDs carried in this very stream
	@# do not exist by the time the objects that depend on them are validated.
	@# Against a bare cluster every ProviderClass fails to map ("no matches for
	@# kind ProviderClass") and every namespaced object 404s on
	@# `banlieue-system`. Do not "optimise" this prerequisite away.
	@echo "Validating bootstrap --dry-run output (server-side)..."
	@cargo run -q -p banlieue -- bootstrap operator \
	  --namespace $(NAMESPACE) --version local-dev --dry-run \
	  | kubectl --kubeconfig $(KIND_KUBECONFIG) apply --dry-run=server -f - >/dev/null
	@echo "✓ --dry-run manifests are accepted by the apiserver"

kind-e2e-escape-hatch: kind-bootstrap-install ## e2e: `bootstrap provider <backend>` installs a standalone, unowned workload
	@echo "Installing a standalone $(E2E_ESCAPE_BACKEND) provider (ADR-0013 escape hatch)..."
	@KUBECONFIG=$(KIND_KUBECONFIG) cargo run -q -p banlieue -- \
	  bootstrap provider $(E2E_ESCAPE_BACKEND) --namespace $(NAMESPACE) --version local-dev
	@kubectl --kubeconfig $(KIND_KUBECONFIG) -n $(NAMESPACE) \
	  get deployment banlieue-provider-$(E2E_ESCAPE_BACKEND) >/dev/null
	@kubectl --kubeconfig $(KIND_KUBECONFIG) -n $(NAMESPACE) \
	  get serviceaccount banlieue-provider-$(E2E_ESCAPE_BACKEND) >/dev/null
	@kubectl --kubeconfig $(KIND_KUBECONFIG) \
	  get clusterrolebinding banlieue-provider-$(E2E_ESCAPE_BACKEND) >/dev/null
	@# The namespaced Role is the security-relevant half of the standalone
	@# install (security review 2026-07-31, CHAIN-002): Secret access lives HERE,
	@# scoped to the install namespace, and deliberately NOT in the cluster-wide
	@# ClusterRole above — which is bound to every provider pod and would
	@# therefore reach every Secret in the cluster.
	@kubectl --kubeconfig $(KIND_KUBECONFIG) -n $(NAMESPACE) \
	  get role banlieue-provider-$(E2E_ESCAPE_BACKEND) >/dev/null
	@kubectl --kubeconfig $(KIND_KUBECONFIG) -n $(NAMESPACE) \
	  get rolebinding banlieue-provider-$(E2E_ESCAPE_BACKEND) >/dev/null
	@# Secret access must be `get` only. `list`/`watch` cannot be constrained by
	@# resourceNames, so granting them here would re-open enumeration of every
	@# Secret in the namespace.
	@verbs=$$(kubectl --kubeconfig $(KIND_KUBECONFIG) -n $(NAMESPACE) \
	    get role banlieue-provider-$(E2E_ESCAPE_BACKEND) \
	    -o jsonpath='{range .rules[?(@.resources[0]=="secrets")]}{.verbs}{end}'); \
	  case "$$verbs" in \
	    *list*|*watch*) \
	      echo "ERROR: standalone provider Role grants Secret enumeration: $$verbs"; exit 1 ;; \
	    *get*) ;; \
	    *) echo "ERROR: standalone provider Role has no Secret get rule (got: $$verbs)"; exit 1 ;; \
	  esac
	@# And the cluster-wide role must hold NO Secret access at all.
	@cw=$$(kubectl --kubeconfig $(KIND_KUBECONFIG) \
	    get clusterrole banlieue-provider-$(E2E_ESCAPE_BACKEND) \
	    -o jsonpath='{range .rules[?(@.resources[0]=="secrets")]}{.verbs}{end}'); \
	  if [ -n "$$cw" ]; then \
	    echo "ERROR: cluster-wide provider ClusterRole grants Secret access ($$cw);"; \
	    echo "       it is bound to every provider pod, so this reaches EVERY Secret."; exit 1; \
	  fi
	@echo "✓ Secret access is namespaced and get-only; none cluster-wide"
	@# The escape hatch is deliberately NOT owned by any Provider — the operator
	@# must neither adopt nor garbage-collect it (ADR-0013).
	@owners=$$(kubectl --kubeconfig $(KIND_KUBECONFIG) -n $(NAMESPACE) \
	    get deployment banlieue-provider-$(E2E_ESCAPE_BACKEND) \
	    -o jsonpath='{.metadata.ownerReferences}'); \
	  if [ -n "$$owners" ]; then \
	    echo "ERROR: a statically installed provider must be unowned, got: $$owners"; exit 1; \
	  fi
	@echo "✓ escape hatch installed an unowned standalone workload"
	@kubectl --kubeconfig $(KIND_KUBECONFIG) -n $(NAMESPACE) \
	  delete deployment banlieue-provider-$(E2E_ESCAPE_BACKEND) >/dev/null
	@kubectl --kubeconfig $(KIND_KUBECONFIG) \
	  delete clusterrolebinding banlieue-provider-$(E2E_ESCAPE_BACKEND) >/dev/null
	@kubectl --kubeconfig $(KIND_KUBECONFIG) -n $(NAMESPACE) \
	  delete role,rolebinding banlieue-provider-$(E2E_ESCAPE_BACKEND) >/dev/null

kind-e2e-logs: ## Dump operator + provider workload state (run this when e2e fails)
	@echo "── operator deployment ──────────────────────────────────────────────"
	-@kubectl --kubeconfig $(KIND_KUBECONFIG) -n $(NAMESPACE) describe deployment/banlieue-operator
	@echo "── operator logs ────────────────────────────────────────────────────"
	-@kubectl --kubeconfig $(KIND_KUBECONFIG) -n $(NAMESPACE) logs deployment/banlieue-operator --tail=200
	@echo "── e2e namespace ────────────────────────────────────────────────────"
	-@kubectl --kubeconfig $(KIND_KUBECONFIG) -n banlieue-e2e get all,roles,rolebindings,serviceaccounts
	-@kubectl --kubeconfig $(KIND_KUBECONFIG) -n banlieue-e2e get providers -o yaml
	-@kubectl --kubeconfig $(KIND_KUBECONFIG) get providerclasses,clusterrolebindings -l app.kubernetes.io/name=banlieue

# Suite a `kind-e2e-ci` run executes. CI passes one per job, so a failure names
# the contract that broke instead of "the e2e". `all` runs every suite on one
# cluster, which is what a manual workflow_dispatch wants.
E2E_SUITE ?= all

kind-e2e-ci: ## Run e2e suite $(E2E_SUITE) in CI; dumps diagnostics on failure, always tears the cluster down
	@# E2E_INSTALL stays at its `bootstrap` default here: CI must exercise the
	@# install path real users run (`banlieue bootstrap operator`). The
	@# manifest-apply path stays available locally via E2E_INSTALL=manifests.
	@set -e; \
	case "$(E2E_SUITE)" in \
	  all) target=kind-e2e ;; \
	  *) target=kind-e2e-$(E2E_SUITE) ;; \
	esac; \
	if $(MAKE) $$target; then \
	  rc=0; \
	else \
	  rc=$$?; \
	  echo "::error::e2e suite '$(E2E_SUITE)' failed — dumping cluster state"; \
	  $(MAKE) kind-e2e-logs || true; \
	fi; \
	$(MAKE) kind-delete || true; \
	rm -f $(KIND_KUBECONFIG); \
	exit $$rc

# ----- Cluster API contract e2e (ADR-0096 Decision 5) -----------------------
#
# Real CAPI controllers against banlieue's infrastructure CRDs and its
# aggregate ClusterRole, with no hypervisor and no provider running: the test
# writes the infrastructure status a provider would, and asserts CAPI reflects
# it. Always a FRESH cluster of its own (clusterctl init is not re-runnable),
# always torn down afterwards, diagnostics dumped first on failure.
#
# Needs network access (clusterctl fetches CAPI and cert-manager from GitHub)
# and a kind that runs $(CAPI_KIND_NODE_IMAGE): CAPI $(CAPI_VERSION) needs a
# management cluster of Kubernetes v1.33 or newer, which needs kind v0.30+
# (KIND_VERSION is older; put a newer kind first on PATH).

CAPI_KIND_CLUSTER_NAME ?= banlieue-capi
CAPI_KIND_NODE_IMAGE   ?= kindest/node:v1.34.11@sha256:44e222ee2132dab25ff87301682f89eb82c7880ea3a1bf543bfe9708fd08d67d
CAPI_KIND_KUBECONFIG    = $(CURDIR)/.kind-kubeconfig-$(CAPI_KIND_CLUSTER_NAME)
CAPI_KUBECTL            = kubectl --kubeconfig $(CAPI_KIND_KUBECONFIG)

# The local clusterctl repository: {base}/infrastructure-banlieue/{version}/,
# the layout clusterctl requires for a file:// provider URL.
CLUSTERCTL_REPO_DIR ?= $(CURDIR)/target/clusterctl/repository

# Image tag for the e2e components. Never loaded into the cluster, so
# banlieue's own pods stay in ImagePullBackOff: the contract under test is
# CAPI against the CRDs and RBAC, and a running vSphere provider would race
# the test for the VSphereMachine status it writes.
CAPI_E2E_IMAGE_TAG ?= capi-e2e-not-pulled

clusterctl-local-repo: ## Build a local clusterctl repository + config from this tree in $(CLUSTERCTL_REPO_DIR)
	@rm -rf $(CLUSTERCTL_REPO_DIR)
	@$(MAKE) --no-print-directory clusterctl-components \
	  CLUSTERCTL_IMAGE_TAG=$(CAPI_E2E_IMAGE_TAG) \
	  CLUSTERCTL_OUT_DIR=$(CLUSTERCTL_REPO_DIR)/infrastructure-banlieue/$(CLUSTERCTL_RELEASE_TAG)
	@printf '%s\n' \
	  '# Generated by `make clusterctl-local-repo`.' \
	  'providers:' \
	  '  - name: banlieue' \
	  '    type: InfrastructureProvider' \
	  '    url: file://$(CLUSTERCTL_REPO_DIR)/infrastructure-banlieue/$(CLUSTERCTL_RELEASE_TAG)/infrastructure-components.yaml' \
	  > $(CLUSTERCTL_REPO_DIR)/clusterctl.yaml
	@echo "✓ wrote $(CLUSTERCTL_REPO_DIR)/clusterctl.yaml"

kind-capi-delete: ## Delete the CAPI e2e kind cluster
	@if kind get clusters 2>/dev/null | grep -qx $(CAPI_KIND_CLUSTER_NAME); then \
		kind delete cluster --name $(CAPI_KIND_CLUSTER_NAME); \
	else \
		echo "✓ no cluster named '$(CAPI_KIND_CLUSTER_NAME)', nothing to delete"; \
	fi
	@rm -f $(CAPI_KIND_KUBECONFIG)

kind-capi-create: kind-install kind-capi-delete ## Create a fresh kind cluster for the CAPI e2e
	@echo "Creating kind cluster '$(CAPI_KIND_CLUSTER_NAME)' ($(CAPI_KIND_NODE_IMAGE))..."
	@kind create cluster --name $(CAPI_KIND_CLUSTER_NAME) --image $(CAPI_KIND_NODE_IMAGE) \
	  --kubeconfig $(CAPI_KIND_KUBECONFIG) --wait 180s

kind-capi-init: clusterctl-install clusterctl-local-repo ## clusterctl init: CAPI $(CAPI_VERSION) + banlieue from the local repository
	@echo "clusterctl init: CAPI $(CAPI_VERSION), banlieue $(CLUSTERCTL_RELEASE_TAG) (local repository)..."
	@CLUSTERCTL_DISABLE_VERSIONCHECK=true $(CLUSTERCTL) init \
	  --config $(CLUSTERCTL_REPO_DIR)/clusterctl.yaml \
	  --kubeconfig $(CAPI_KIND_KUBECONFIG) \
	  --core cluster-api:$(CAPI_VERSION) \
	  --bootstrap kubeadm:$(CAPI_VERSION) \
	  --control-plane kubeadm:$(CAPI_VERSION) \
	  --infrastructure banlieue:$(CLUSTERCTL_RELEASE_TAG)
	@# Wait for CAPI core only: its webhooks must answer before the test
	@# creates a Cluster. banlieue's pods are never expected to be ready.
	@$(CAPI_KUBECTL) -n capi-system rollout status \
	  deployment/capi-controller-manager --timeout=300s

kind-e2e-capi: ## e2e: CAPI core drives banlieue infrastructure objects (fresh cluster, always torn down)
	@# CAPI_E2E_KEEP=1 keeps the cluster for debugging; delete it afterwards
	@# with `make kind-capi-delete`.
	@if $(MAKE) --no-print-directory kind-capi-create && \
	   $(MAKE) --no-print-directory kind-capi-init && \
	   KUBECONFIG=$(CAPI_KIND_KUBECONFIG) \
	   cargo test -p banlieue-operator --test e2e_capi_contract -- \
	     --ignored --nocapture --test-threads=1; then \
	  rc=0; \
	else \
	  rc=$$?; \
	  echo "::error::CAPI contract e2e failed, dumping cluster state"; \
	  $(MAKE) --no-print-directory kind-e2e-capi-logs || true; \
	fi; \
	if [ -z "$(CAPI_E2E_KEEP)" ]; then $(MAKE) --no-print-directory kind-capi-delete || true; fi; \
	if [ $$rc -eq 0 ]; then echo "✓ e2e_capi_contract passed"; fi; \
	exit $$rc

# ----- CAPI bootstrap-data e2e (ADR-0129) -------------------------------------
#
# Real bootstrap data, nothing faked: kubeadm's control-plane and bootstrap
# providers render it, Cluster API adopts the machines and publishes
# dataSecretName, and banlieue-controller copies it into the InfraMachine.
# The controller runs as a LOCAL binary under its own ServiceAccount's
# identity (scripts/kind-capi-controller.sh), so it reads Secrets only where
# a Role allows, as in production. No host provider runs. Same cluster
# requirements as kind-e2e-capi above.

CAPI_BOOTSTRAP_POLICY = deploy/admission/capi-bootstrap-data-authorization.yaml
BANLIEUE_BIN         ?= $(or $(CARGO_TARGET_DIR),$(CURDIR)/target)/debug/banlieue

kind-e2e-capi-bootstrap: ## e2e: CAPI bootstrap data reaches banlieue InfraMachines (ADR-0129; fresh cluster, always torn down)
	@# CAPI_E2E_KEEP=1 keeps the cluster for debugging.
	@if $(MAKE) --no-print-directory kind-capi-create && \
	   $(MAKE) --no-print-directory kind-e2e-capi-bootstrap-run; then \
	  rc=0; \
	else \
	  rc=$$?; \
	  echo "::error::CAPI bootstrap-data e2e failed, dumping cluster state"; \
	  $(MAKE) --no-print-directory kind-e2e-capi-logs || true; \
	fi; \
	if [ -z "$(CAPI_E2E_KEEP)" ]; then $(MAKE) --no-print-directory kind-capi-delete || true; fi; \
	if [ $$rc -eq 0 ]; then echo "✓ e2e_capi_bootstrap_data passed"; fi; \
	exit $$rc

kind-e2e-capi-bootstrap-run: ## Run the bootstrap-data e2e on an existing CAPI kind cluster ($(CAPI_KIND_KUBECONFIG))
	@$(MAKE) --no-print-directory kind-capi-init
	@$(CAPI_KUBECTL) apply -f $(CAPI_BOOTSTRAP_POLICY)
	@cargo build -q -p banlieue
	@CAPI_KIND_KUBECONFIG=$(CAPI_KIND_KUBECONFIG) BANLIEUE_BIN=$(BANLIEUE_BIN) \
	  scripts/kind-capi-controller.sh start
	@if KUBECONFIG=$(CAPI_KIND_KUBECONFIG) \
	   cargo test -p banlieue-operator --test e2e_capi_bootstrap_data -- \
	     --ignored --nocapture --test-threads=1; then \
	  CAPI_KIND_KUBECONFIG=$(CAPI_KIND_KUBECONFIG) scripts/kind-capi-controller.sh stop; \
	else \
	  rc=$$?; \
	  CAPI_KIND_KUBECONFIG=$(CAPI_KIND_KUBECONFIG) LOG_TAIL=200 scripts/kind-capi-controller.sh stop; \
	  exit $$rc; \
	fi

kind-e2e-capi-logs: ## Dump CAPI + banlieue state from the CAPI e2e cluster
	@echo "── providers ───────────────────────────────────────────────────────"
	-@$(CAPI_KUBECTL) get providers.clusterctl.cluster.x-k8s.io -A
	@echo "── CAPI core logs ──────────────────────────────────────────────────"
	-@$(CAPI_KUBECTL) -n capi-system logs deployment/capi-controller-manager --tail=200
	@echo "── e2e objects ─────────────────────────────────────────────────────"
	-@$(CAPI_KUBECTL) -n banlieue-capi-e2e get clusters.cluster.x-k8s.io,machines.cluster.x-k8s.io,vsphereclusters,vspheremachines -o yaml
	-@$(CAPI_KUBECTL) get clusterrole banlieue-capi-infrastructure -o yaml
	@echo "── CAPI-owned banlieue machines (all namespaces) ─────────────────────"
	-@$(CAPI_KUBECTL) get machines.cluster.x-k8s.io,cloudhypervisormachines -A -o yaml

kind-up: kind-create kind-deploy-crds ## One-shot: create cluster + apply CRDs (controller still runs locally)
	@echo ""
	@echo "✓ kind cluster '$(KIND_CLUSTER_NAME)' is ready with CRDs applied."
	@echo ""
	@echo "Run the controller locally (out-of-cluster) with:"
	@echo "    make run-local"
	@echo ""
	@echo "Or build + deploy the controller in-cluster:"
	@echo "    make kind-load"
	@echo "    make kind-deploy-controller"
	@echo ""
	@echo "Apply an example VirtualMachine with:"
	@echo "    $(KIND_KUBECTL) apply -f examples/"

kind-status: ## Show cluster, controller, and CR status
	@echo "=== kind clusters ==="
	@kind get clusters 2>/dev/null || echo "(none)"
	@echo ""
	@echo "=== controller pods (namespace $(NAMESPACE)) ==="
	@$(KIND_KUBECTL) -n $(NAMESPACE) get pods 2>/dev/null || echo "(cluster unreachable or namespace absent)"
	@echo ""
	@echo "=== banlieue CRs (all namespaces) ==="
	@for k in providers virtualmachines vmclasses vmimages vspheremachines; do \
		echo "--- $$k ---"; \
		$(KIND_KUBECTL) get $$k -A 2>/dev/null || echo "(unreachable or CRD missing)"; \
	done

# ----- Dev VM cluster (k0s on Cloud Hypervisor or libvirt VMs) --------------

# Bootstraps a 4-node k0s cluster (3 controller+worker, 1 worker) on Kairos
# Hadron VMs via scripts/bootstrap-k0s-cluster.sh + k0sctl. The nodes are
# Cloud Hypervisor VMs by default (ADR-0099), libvirt domains with
# K0S_DEFAULT_VMM=libvirt. Both only run on a Linux KVM host, so the
# k0s-remote-* targets rsync the script to K0S_HYPERVISOR and run it there
# over SSH instead of locally on macOS.

K0S_SCRIPT             := ./scripts/bootstrap-k0s-cluster.sh
K0S_VM_COUNT           ?= 4
K0S_VCPUS              ?= 2
K0S_MEM_MB             ?= 8192
K0S_DISK_GB            ?= 25
K0S_VM_PREFIX          ?= k0s
K0S_CLUSTER_NAME       ?= $(K0S_VM_PREFIX)-cluster
K0S_NODE_ROLES         ?= controller+worker controller+worker controller+worker worker

K0S_LIBVIRT_URI        ?= qemu:///system
K0S_LIBVIRT_NETWORK    ?= default
K0S_LIBVIRT_POOL       ?= default
# Left empty by default so bootstrap-k0s-cluster.sh's own default (generic)
# applies; set explicitly to override.
K0S_OS_VARIANT         ?=
K0S_IMAGE_URL          ?= https://github.com/kairos-io/kairos/releases/download/v4.4.0/kairos-hadron-v0.6.3-core-amd64-generic-v4.4.0.iso
# Path to a locally-downloaded Kairos installer ISO, to use instead of
# downloading K0S_IMAGE_URL.
K0S_BASE_IMAGE_PATH    ?=
# k0s version k0sctl installs on every node. Left empty so the bootstrap
# script's own default applies.
K0S_VERSION            ?=
# k0sctl OS-detection override per host (k0sctl doesn't know Hadron).
# Left empty so the script's default (debian) applies.
K0SCTL_OS_OVERRIDE     ?=

K0S_SSH_PUBKEY         ?= $(HOME)/.ssh/id_ed25519.pub
# Defaults to your own (Mac-side) username -- the VMs get a sudoer account
# matching it, not root. Override to SSH_USER=root for the old behavior.
K0S_SSH_USER           ?= $(USER)
K0S_WORKDIR            ?= $(HOME)/.local/share/k0s-bootstrap
# Set to join each VM to your tailnet on first boot.
K0S_TAILSCALE_AUTHKEY  ?=
# Set to delete the VMs' tailnet devices on destroy (admin console -> Settings
# -> Keys -> API access tokens). Tailnet defaults to "-" (the default tailnet).
K0S_TAILSCALE_API_KEY  ?=
K0S_TAILSCALE_TAILNET  ?=
# Space-separated extra hostnames/IPs for the API server cert's SANs, e.g.
# a stable DNS name pointed at whichever address you connect through.
K0S_EXTRA_SANS         ?=
# Lift k0s's default control-plane taint on controller+worker nodes: the
# topology's only worker is reserved for image builds (tainted
# dedicated=imagebuild), so everything else -- kairos-operator, local-path,
# banlieue -- schedules on the controllers. Set to false to keep the stock
# taint, e.g. with additional general-purpose workers.
K0S_NO_TAINTS          ?= true
# Control plane VIP in CIDR form, e.g. 192.0.2.10/24 (ADR-0086): keepalived
# floats it between the controllers and k0s balances the API behind it. It
# becomes the external address, a cert SAN and the kubeconfig server. Required
# when K0S_NODE_ROLES has more than one controller; pick a free address on the
# nodes' network, outside DHCP and any MetalLB pool. The VRRP password is
# generated into the work dir (or set API_VIP_AUTH_PASS in BANLIEUE_ENV_FILE).
K0S_API_VIP            ?=
# VRRP virtual router ID; unique on the broadcast domain. Empty = 51.
K0S_API_VIP_ROUTER_ID  ?=
# true to accept a multi-controller cluster with no VIP (one entry point).
K0S_NO_API_VIP         ?=
# Empty = true: disable konnectivity, as both backends build flat networks
# where the API servers reach kubelets and pods directly (ADR-0086).
K0S_DISABLE_KONNECTIVITY ?=
# The address every in-cluster component dials, when there is no VIP.
# Defaults to the first controller's address. With K0S_API_VIP set, leave
# empty: the VIP is the external address.
K0S_API_EXTERNAL_ADDRESS ?=
# Address the generated kubeconfig points at. Defaults to the VIP, else the
# first controller's Tailscale IP, else its internal address.
K0S_KUBECONFIG_SERVER  ?=
# Worker node to dedicate to image builds (label banlieue.io/imagebuild=true,
# taint dedicated=imagebuild:NoSchedule). Empty = the script picks the last
# pure worker in K0S_NODE_ROLES.
K0S_IMAGEBUILD_NODE    ?=
# The VMM of every node K0S_NODE_VMMS does not name (ADR-0099). Empty means
# the script's default, cloud-hypervisor: a plain CH VM run by systemd units
# on the host, which needs K0S_CH_FIRMWARE and passwordless sudo, and joins
# K0S_CH_BRIDGE (empty: the bridge of K0S_LIBVIRT_NETWORK). A cluster built
# on libvirt sets K0S_DEFAULT_VMM=libvirt; the script refuses one that does
# not rather than build or destroy the wrong VMs.
K0S_DEFAULT_VMM        ?=
# Per-node VMM, one entry per VM: libvirt or cloud-hypervisor.
K0S_NODE_VMMS          ?=
# Cloud Hypervisor nodes that expose nested virtualization (/dev/kvm, for the
# image pre-lay Job) and get the label banlieue.io/kvm=true: imagebuild, all,
# none, or "<name> ...". Empty means the script's default, imagebuild (the
# K0S_IMAGEBUILD_NODE nodes). Every other CH node gets nested=off. Needs
# nested=1 on the host's kvm_intel/kvm_amd.
K0S_NESTED_VIRT        ?=
K0S_CH_FIRMWARE        ?=
K0S_CH_BRIDGE          ?=
# Nodes to add to a RUNNING cluster with `k0s-join`, each in its NODE_ROLES
# role (ADR-0099). A new controller copies the running controller's
# /etc/k0s; no existing controller is written to, unlike k0s-config +
# k0s-apply.
K0S_JOIN_NODES         ?=
K0S_JOIN_CONTROLLER    ?=

K0S_HYPERVISOR         ?=
K0S_HYPERVISOR_USER    ?= root
K0S_HYPERVISOR_KEY     ?= $(HOME)/.ssh/id_ed25519
K0S_REMOTE_DIR         ?= /root/k0s-bootstrap
K0S_REMOTE_WORKDIR     ?= $(K0S_REMOTE_DIR)/work
# Only the *public* key is synced by k0s-sync. The matching private key must
# exist at this path on K0S_HYPERVISOR yourself (the script SSHes into the
# new guest VMs from wherever it runs) -- copy it over only if you're fine
# with that key living on the hypervisor too:
#   scp -i $(K0S_HYPERVISOR_KEY) $(K0S_HYPERVISOR_KEY) $(K0S_HYPERVISOR_USER)@$(K0S_HYPERVISOR):$(K0S_REMOTE_DIR)/
K0S_REMOTE_SSH_PRIVKEY ?= $(K0S_REMOTE_DIR)/$(notdir $(K0S_HYPERVISOR_KEY))
K0S_SSH                := ssh -i $(K0S_HYPERVISOR_KEY) $(K0S_HYPERVISOR_USER)@$(K0S_HYPERVISOR)

K0S_ENV = VM_COUNT=$(K0S_VM_COUNT) VCPUS=$(K0S_VCPUS) MEM_MB=$(K0S_MEM_MB) DISK_GB=$(K0S_DISK_GB) \
	VM_PREFIX=$(K0S_VM_PREFIX) CLUSTER_NAME=$(K0S_CLUSTER_NAME) NODE_ROLES="$(K0S_NODE_ROLES)" \
	LIBVIRT_URI=$(K0S_LIBVIRT_URI) LIBVIRT_NETWORK=$(K0S_LIBVIRT_NETWORK) LIBVIRT_POOL=$(K0S_LIBVIRT_POOL) \
	OS_VARIANT=$(K0S_OS_VARIANT) IMAGE_URL=$(K0S_IMAGE_URL) \
	BASE_IMAGE_PATH=$(K0S_BASE_IMAGE_PATH) TAILSCALE_AUTHKEY=$(K0S_TAILSCALE_AUTHKEY) EXTRA_SANS="$(K0S_EXTRA_SANS)" \
	TAILSCALE_API_KEY=$(K0S_TAILSCALE_API_KEY) TAILSCALE_TAILNET=$(K0S_TAILSCALE_TAILNET) \
	API_EXTERNAL_ADDRESS=$(K0S_API_EXTERNAL_ADDRESS) KUBECONFIG_SERVER=$(K0S_KUBECONFIG_SERVER) \
	API_VIP=$(K0S_API_VIP) API_VIP_ROUTER_ID=$(K0S_API_VIP_ROUTER_ID) NO_API_VIP=$(K0S_NO_API_VIP) \
	K0S_DISABLE_KONNECTIVITY=$(K0S_DISABLE_KONNECTIVITY) \
	NO_TAINTS=$(K0S_NO_TAINTS) K0S_VERSION=$(K0S_VERSION) IMAGEBUILD_NODE=$(K0S_IMAGEBUILD_NODE) \
	K0SCTL_OS_OVERRIDE=$(K0SCTL_OS_OVERRIDE) \
	DEFAULT_VMM=$(K0S_DEFAULT_VMM) NODE_VMMS="$(K0S_NODE_VMMS)" NESTED_VIRT="$(K0S_NESTED_VIRT)" CH_FIRMWARE=$(K0S_CH_FIRMWARE) CH_BRIDGE=$(K0S_CH_BRIDGE) \
	JOIN_NODES="$(K0S_JOIN_NODES)" JOIN_CONTROLLER=$(K0S_JOIN_CONTROLLER) \
	SSH_PUBKEY=$(K0S_SSH_PUBKEY) SSH_USER=$(K0S_SSH_USER) WORKDIR=$(K0S_WORKDIR)

k0s-all: ## Full idempotent k0s bootstrap: VMs -> k0sctl config -> apply -> kubeconfig (on this KVM host)
	$(K0S_ENV) $(K0S_SCRIPT) all

k0s-vms: ## Create/ensure the k0s dev VMs exist and are running (Cloud Hypervisor by default, on this KVM host)
	$(K0S_ENV) $(K0S_SCRIPT) vms

k0s-config: ## (Re)generate k0sctl.yaml from the current k0s VM IPs
	$(K0S_ENV) $(K0S_SCRIPT) config

k0s-apply: ## Run k0sctl apply for the k0s dev cluster
	$(K0S_ENV) $(K0S_SCRIPT) apply

k0s-kubeconfig: ## Fetch the k0s dev cluster kubeconfig into $(K0S_WORKDIR)/kubeconfig
	$(K0S_ENV) $(K0S_SCRIPT) kubeconfig

k0s-label: ## Label+taint the imagebuild worker (banlieue.io/imagebuild=true, dedicated=imagebuild:NoSchedule)
	$(K0S_ENV) $(K0S_SCRIPT) label

k0s-join: ## Join K0S_JOIN_NODES (workers or controllers) to a RUNNING cluster, without rewriting its controllers (ADR-0099)
	$(K0S_ENV) $(K0S_SCRIPT) join

k0s-script-test: ## Unit-test bootstrap-k0s-cluster.sh (CH node units, join targets; no host needed)
	scripts/bootstrap-k0s-cluster-test.sh

k0s-destroy: ## Destroy the k0s dev VMs and remove generated config/disks
	$(K0S_ENV) $(K0S_SCRIPT) destroy

k0s-clean: ## Remove the local k0s bootstrap workdir (downloaded image, disks, seed isos)
	rm -rf "$(K0S_WORKDIR)"

k0s-sync: ## Copy the bootstrap script + pubkey onto $(K0S_HYPERVISOR)
	$(K0S_SSH) 'mkdir -p $(K0S_REMOTE_DIR) && command -v rsync >/dev/null || apt-get install -y -qq rsync'
	rsync -az -e "ssh -i $(K0S_HYPERVISOR_KEY)" $(K0S_SCRIPT) $(K0S_SSH_PUBKEY) $(K0S_HYPERVISOR_USER)@$(K0S_HYPERVISOR):$(K0S_REMOTE_DIR)/

K0S_REMOTE_ENV = VM_COUNT=$(K0S_VM_COUNT) VCPUS=$(K0S_VCPUS) MEM_MB=$(K0S_MEM_MB) DISK_GB=$(K0S_DISK_GB) \
	VM_PREFIX=$(K0S_VM_PREFIX) CLUSTER_NAME=$(K0S_CLUSTER_NAME) NODE_ROLES="$(K0S_NODE_ROLES)" \
	LIBVIRT_URI=qemu:///system LIBVIRT_NETWORK=$(K0S_LIBVIRT_NETWORK) LIBVIRT_POOL=$(K0S_LIBVIRT_POOL) \
	OS_VARIANT=$(K0S_OS_VARIANT) IMAGE_URL=$(K0S_IMAGE_URL) \
	BASE_IMAGE_PATH=$(K0S_BASE_IMAGE_PATH) TAILSCALE_AUTHKEY=$(K0S_TAILSCALE_AUTHKEY) EXTRA_SANS="$(K0S_EXTRA_SANS)" \
	TAILSCALE_API_KEY=$(K0S_TAILSCALE_API_KEY) TAILSCALE_TAILNET=$(K0S_TAILSCALE_TAILNET) \
	API_EXTERNAL_ADDRESS=$(K0S_API_EXTERNAL_ADDRESS) KUBECONFIG_SERVER=$(K0S_KUBECONFIG_SERVER) \
	API_VIP=$(K0S_API_VIP) API_VIP_ROUTER_ID=$(K0S_API_VIP_ROUTER_ID) NO_API_VIP=$(K0S_NO_API_VIP) \
	K0S_DISABLE_KONNECTIVITY=$(K0S_DISABLE_KONNECTIVITY) \
	NO_TAINTS=$(K0S_NO_TAINTS) K0S_VERSION=$(K0S_VERSION) IMAGEBUILD_NODE=$(K0S_IMAGEBUILD_NODE) \
	K0SCTL_OS_OVERRIDE=$(K0SCTL_OS_OVERRIDE) \
	DEFAULT_VMM=$(K0S_DEFAULT_VMM) NODE_VMMS="$(K0S_NODE_VMMS)" NESTED_VIRT="$(K0S_NESTED_VIRT)" CH_FIRMWARE=$(K0S_CH_FIRMWARE) CH_BRIDGE=$(K0S_CH_BRIDGE) \
	JOIN_NODES="$(K0S_JOIN_NODES)" JOIN_CONTROLLER=$(K0S_JOIN_CONTROLLER) \
	SSH_USER=$(K0S_SSH_USER) WORKDIR=$(K0S_REMOTE_WORKDIR) \
	SSH_PUBKEY=$(K0S_REMOTE_DIR)/$(notdir $(K0S_SSH_PUBKEY)) SSH_PRIVKEY=$(K0S_REMOTE_SSH_PRIVKEY)

k0s-remote-all: k0s-sync ## Run 'k0s-all' on $(K0S_HYPERVISOR) over SSH instead of locally
	$(K0S_SSH) 'cd $(K0S_REMOTE_DIR) && $(K0S_REMOTE_ENV) ./bootstrap-k0s-cluster.sh all'

k0s-remote-vms: k0s-sync ## Run 'k0s-vms' on $(K0S_HYPERVISOR) over SSH instead of locally
	$(K0S_SSH) 'cd $(K0S_REMOTE_DIR) && $(K0S_REMOTE_ENV) ./bootstrap-k0s-cluster.sh vms'

k0s-remote-config: k0s-sync ## Run 'k0s-config' on $(K0S_HYPERVISOR) over SSH instead of locally
	$(K0S_SSH) 'cd $(K0S_REMOTE_DIR) && $(K0S_REMOTE_ENV) ./bootstrap-k0s-cluster.sh config'

k0s-remote-apply: k0s-sync ## Run 'k0s-apply' on $(K0S_HYPERVISOR) over SSH instead of locally
	$(K0S_SSH) 'cd $(K0S_REMOTE_DIR) && $(K0S_REMOTE_ENV) ./bootstrap-k0s-cluster.sh apply'

k0s-remote-kubeconfig: k0s-sync ## Run 'k0s-kubeconfig' on $(K0S_HYPERVISOR) over SSH instead of locally
	$(K0S_SSH) 'cd $(K0S_REMOTE_DIR) && $(K0S_REMOTE_ENV) ./bootstrap-k0s-cluster.sh kubeconfig'

k0s-remote-label: k0s-sync ## Run 'k0s-label' on $(K0S_HYPERVISOR) over SSH instead of locally
	$(K0S_SSH) 'cd $(K0S_REMOTE_DIR) && $(K0S_REMOTE_ENV) ./bootstrap-k0s-cluster.sh label'

k0s-remote-join: k0s-sync ## Run 'k0s-join' on $(K0S_HYPERVISOR) over SSH instead of locally
	$(K0S_SSH) 'cd $(K0S_REMOTE_DIR) && $(K0S_REMOTE_ENV) ./bootstrap-k0s-cluster.sh join'

k0s-remote-destroy: k0s-sync ## Run 'k0s-destroy' on $(K0S_HYPERVISOR) over SSH instead of locally
	$(K0S_SSH) 'cd $(K0S_REMOTE_DIR) && $(K0S_REMOTE_ENV) ./bootstrap-k0s-cluster.sh destroy'

k0s-fetch-kubeconfig: ## Pull the generated kubeconfig from $(K0S_HYPERVISOR) into $(K0S_WORKDIR)
	mkdir -p "$(K0S_WORKDIR)"
	scp -i $(K0S_HYPERVISOR_KEY) $(K0S_HYPERVISOR_USER)@$(K0S_HYPERVISOR):$(K0S_REMOTE_WORKDIR)/kubeconfig "$(K0S_WORKDIR)/kubeconfig"

# ----- Secret scanning (gitleaks) ------------------------------------------------
#
# The same gate as bindy's: `make gitleaks` scans the whole git history (CI runs it on
# every pull request and push to main, .github/workflows/gitleaks.yaml), and
# `make install-git-hooks` makes every commit scan its staged changes first. gitleaks is
# pinned by version AND by the SHA-256 of each platform's download, installed into
# GITLEAKS_DIR: no sudo, nothing unverified. Bump the version and all four digests together
# (they are in the release's gitleaks_<version>_checksums.txt).
GITLEAKS_VERSION             ?= 8.30.1
GITLEAKS_SHA256_linux_x64    ?= 551f6fc83ea457d62a0d98237cbad105af8d557003051f41f3e7ca7b3f2470eb
GITLEAKS_SHA256_linux_arm64  ?= e4a487ee7ccd7d3a7f7ec08657610aa3606637dab924210b3aee62570fb4b080
GITLEAKS_SHA256_darwin_x64   ?= dfe101a4db2255fc85120ac7f3d25e4342c3c20cf749f2c20a18081af1952709
GITLEAKS_SHA256_darwin_arm64 ?= b40ab0ae55c505963e365f271a8d3846efbc170aa17f2607f13df610a9aeb6a5
GITLEAKS_DIR      ?= $(CURDIR)/target/tools
GITLEAKS_PLATFORM := $(shell uname -s | tr '[:upper:]' '[:lower:]')_$(patsubst x86_64,x64,$(patsubst aarch64,arm64,$(shell uname -m)))
GITLEAKS          ?= $(GITLEAKS_DIR)/gitleaks-$(GITLEAKS_VERSION)
GITLEAKS_FLAGS    ?= --no-banner --redact --verbose --config .gitleaks.toml --gitleaks-ignore-path .gitleaksignore

.PHONY: gitleaks gitleaks-install gitleaks-staged install-git-hooks pre-commit-gitleaks-test

gitleaks-install: ## Install gitleaks GITLEAKS_VERSION into GITLEAKS_DIR, checked against its pinned SHA-256
	@[ -x "$(GITLEAKS)" ] || { \
	  sha="$(GITLEAKS_SHA256_$(GITLEAKS_PLATFORM))"; \
	  [ -n "$$sha" ] || { echo "gitleaks-install: no pinned digest for $(GITLEAKS_PLATFORM)" >&2; exit 1; }; \
	  tgz="gitleaks_$(GITLEAKS_VERSION)_$(GITLEAKS_PLATFORM).tar.gz"; \
	  tmp=$$(mktemp -d); trap 'rm -rf "$$tmp"' EXIT; \
	  curl -sSLf --retry 3 --retry-all-errors --retry-delay 2 -o "$$tmp/$$tgz" \
	    "https://github.com/gitleaks/gitleaks/releases/download/v$(GITLEAKS_VERSION)/$$tgz" && \
	  { command -v sha256sum >/dev/null && sum="sha256sum" || sum="shasum -a 256"; \
	    echo "$$sha  $$tmp/$$tgz" | $$sum -c - >/dev/null; } && \
	  tar -xzf "$$tmp/$$tgz" -C "$$tmp" gitleaks && \
	  mkdir -p "$(GITLEAKS_DIR)" && install -m 0755 "$$tmp/gitleaks" "$(GITLEAKS)" && \
	  echo "gitleaks $(GITLEAKS_VERSION) installed in $(GITLEAKS_DIR)"; }

gitleaks: gitleaks-install ## Scan the whole git history for secrets (.gitleaks.toml, .gitleaksignore)
	@$(GITLEAKS) git $(GITLEAKS_FLAGS) .

gitleaks-staged: gitleaks-install ## Scan only the staged changes for secrets (what the pre-commit hook runs)
	@$(GITLEAKS) git $(GITLEAKS_FLAGS) --pre-commit --staged .

install-git-hooks: ## Install the pre-commit hook that runs gitleaks on the staged changes
	@hooks=$$(git rev-parse --git-path hooks); \
	  top=$$(cd "$$(git rev-parse --git-common-dir)/.." && pwd); \
	  hook="$$hooks/pre-commit"; target="$$top/scripts/pre-commit-gitleaks.sh"; \
	  if [ -e "$$hook" ] && [ "$$(readlink "$$hook")" != "$$target" ]; then \
	    echo "install-git-hooks: $$hook already exists and is not this hook; not replacing it" >&2; exit 1; \
	  fi; \
	  mkdir -p "$$hooks" && ln -sf "$$target" "$$hook" && \
	  echo "pre-commit hook installed: $$hook -> scripts/pre-commit-gitleaks.sh (bypass: git commit --no-verify)"

pre-commit-gitleaks-test: ## Test scripts/pre-commit-gitleaks.sh against throwaway repositories (no gitleaks needed)
	@scripts/pre-commit-gitleaks-test.sh
