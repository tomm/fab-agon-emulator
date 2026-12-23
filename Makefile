UNAME_S := $(shell uname)
# Optional cargo features, eg: make FEATURES=esp8266-tls
CARGO_FEATURES := $(if $(FEATURES),--features $(FEATURES))

all:
	# First build agon-cli emulator
	cargo build -r --manifest-path=./agon-cli-emulator/Cargo.toml $(CARGO_FEATURES)
ifeq ($(OS),Windows_NT)
	set FORCE=1 && cargo build -r $(CARGO_FEATURES)
	cp ./target/release/fab-agon-emulator.exe .
else ifeq ($(UNAME_S),Darwin)
	FORCE=1 cargo build -r --target=x86_64-apple-darwin $(CARGO_FEATURES)
	FORCE=1 cargo build -r --target=aarch64-apple-darwin $(CARGO_FEATURES)
	lipo -create -output ./fab-agon-emulator ./target/x86_64-apple-darwin/release/fab-agon-emulator ./target/aarch64-apple-darwin/release/fab-agon-emulator
else
	FORCE=1 cargo build -r $(CARGO_FEATURES)
	cp ./target/release/fab-agon-emulator .
endif

clean:
	rm -f fab-agon-emulator
	cargo clean

install:
ifneq ($(shell ./fab-agon-emulator --prefix),)
	install -D -t $(shell ./fab-agon-emulator --prefix)/share/fab-agon-emulator/ firmware/vdp_*.bin
	install -D -t $(shell ./fab-agon-emulator --prefix)/share/fab-agon-emulator/ firmware/mos_*.bin
	install -D -t $(shell ./fab-agon-emulator --prefix)/share/fab-agon-emulator/ firmware/mos_*.map
	install -Dm755 -t $(shell ./fab-agon-emulator --prefix)/bin/ target/release/fab-agon-emulator
	install -Dm755 -t $(shell ./fab-agon-emulator --prefix)/bin/ target/release/agon-cli-emulator
	install -Dm644 -t $(shell ./fab-agon-emulator --prefix)/share/applications/ dist_scripts/io.github.tomm.fab_agon_emulator.desktop 
	install -Dm644 -t $(shell ./fab-agon-emulator --prefix)/share/icons/hicolor/256x256/apps/ dist_scripts/io.github.tomm.fab_agon_emulator.png
	install -Dm644 -t $(shell ./fab-agon-emulator --prefix)/share/metainfo/ dist_scripts/io.github.tomm.fab_agon_emulator.metainfo.xml
else
	@echo "make install requires an install PREFIX (eg PREFIX=/usr/local make)"
endif
