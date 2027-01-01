# Redliner — common developer tasks.
# CONFIG overrides the scenario file used by `run` / `validate`.
CONFIG ?= configs/graphql-catalog/redliner.yaml

.PHONY: build test lint install test-install test-release test-pprof release release-major release-minor release-patch \
        run validate clean \
        k3s-dev-image

## build the release binary
build:
	cargo build --workspace --release

## run the full test suite
test:
	cargo test --workspace

## lint with clippy, warnings-as-errors
lint:
	cargo clippy --workspace --all-targets -- -D warnings

## install the `redliner` and `redliner-import` binaries into ~/.cargo/bin
install:
	cargo install --path crates/redliner --locked
	cargo install --path crates/redliner-import --locked

## test scripts/install.sh against a fake local release
test-install:
	sh scripts/test-install.sh

## test scripts/release.sh and scripts/changelog-section.sh
test-release:
	sh scripts/test-release.sh

## test deploy/k3s/pprof.sh against a fake redliner, kubectl and curl
test-pprof:
	sh scripts/test-pprof.sh

## prepare a release: bump the version and date the changelog (make release VERSION=0.2.0)
release:
	sh scripts/release.sh $(VERSION)

## prepare a release that bumps one part of the current version: 0.3.0 -> 1.0.0 / 0.4.0 / 0.3.1
release-major release-minor release-patch:
	sh scripts/release.sh $(@:release-%=%)

## run a scenario (make run CONFIG=configs/rest-example/redliner.yaml)
run:
	cargo run -p redliner -- --config $(CONFIG)

## validate a scenario config and exit
validate:
	cargo run -p redliner -- --config $(CONFIG) --validate

## remove build artifacts
clean:
	cargo clean

## build redliner:dev from this checkout and load it into the local K3s (needs sudo);
## run it with: redliner kube --image redliner:dev ...
k3s-dev-image:
	docker build -t redliner:dev .
	docker save redliner:dev | sudo k3s ctr images import -
