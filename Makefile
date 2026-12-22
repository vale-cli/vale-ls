all: build

release:
	cargo release patch --execute

build:
	cargo build --release

test:
	cargo test
