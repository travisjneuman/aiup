.PHONY: build build-fast release check fmt hooks

CARGO ?= cargo

build:
	$(CARGO) build

build-fast:
	$(CARGO) build --profile release-fast

release:
	$(CARGO) build --release

check:
	$(CARGO) check

fmt:
	$(CARGO) fmt --all

hooks:
	git config core.hooksPath scripts/git-hooks
