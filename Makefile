INSTALL ?= install

BIN_NAME = kirad
BIN_PATH = target/release/$(BIN_NAME)
DHT_BIN_PATH = target/release/kira-dht
DNS_BIN_PATH = target/release/kira-dns

PKG_PREFIX = pkg
KIRAD_PKG_PREFIX = $(PKG_PREFIX)/$(BIN_NAME)
DHT_PKG_PREFIX = $(PKG_PREFIX)/kira-dht
DNS_PKG_PREFIX = $(PKG_PREFIX)/kira-dns

PREFIX ?= /usr/local
SYSTEMD_DIR = $(PREFIX)/lib/systemd/system
# drop-in forwarding *.kira.internal lookups to kirad
RESOLVED_DIR = /etc/systemd/resolved.conf.d
BIN_DIR = $(PREFIX)/bin


default: build

.PHONY: build
build:
	cargo build

$(BIN_PATH) $(DHT_BIN_PATH) $(DNS_BIN_PATH):
	cargo build --release

.PHONY: build-release
build-release: # force rebuild of release binary
	cargo build --release

# Daemon with SRv6-based fast forwarding.
# Requires a nightly toolchain with the rust-src component and bpf-linker.
.PHONY: build-srv6
build-srv6:
	cargo build --release --features srv6


DOCFLAGS = --all-features --open --no-deps
.PHONY: doc
doc: lib-doc r2kad-doc forwarding-doc dht-doc dht-core-doc
%-doc:
	cargo doc --package=kira-$* $(DOCFLAGS)

# Compile m4 files
$(PKG_PREFIX)/%: $(PKG_PREFIX)/%.m4 FORCE
	m4 -D BIN_DIR=$(BIN_DIR) $< > $@
# Always compile m4 files to ensure propagation of current BIN_DIR
# Workaround as GNU Make doesn't support wildcard patterns in .PHONY
.PHONY: FORCE
FORCE:

.PHONY: install
install: $(KIRAD_PKG_PREFIX)/kirad.service $(KIRAD_PKG_PREFIX)/kirad@.service $(DHT_PKG_PREFIX)/kira-dht.service $(DNS_PKG_PREFIX)/kira-dns.service $(BIN_PATH) $(DHT_BIN_PATH) $(DNS_BIN_PATH)
	$(INSTALL) -m 755 $(BIN_PATH) $(BIN_DIR)
	$(INSTALL) -m 755 $(DHT_BIN_PATH) $(BIN_DIR)
	$(INSTALL) -m 755 $(DNS_BIN_PATH) $(BIN_DIR)

	$(INSTALL) -Dm 644 $(KIRAD_PKG_PREFIX)/kirad.service $(SYSTEMD_DIR)/kirad.service
	$(INSTALL) -Dm 644 $(KIRAD_PKG_PREFIX)/kirad@.service $(SYSTEMD_DIR)/kirad@.service
	$(INSTALL) -Dm 644 $(DHT_PKG_PREFIX)/kira-dht.service $(SYSTEMD_DIR)/kira-dht.service
	$(INSTALL) -Dm 644 $(DHT_PKG_PREFIX)/kira-dht.socket $(SYSTEMD_DIR)/kira-dht.socket
	$(INSTALL) -Dm 644 $(DNS_PKG_PREFIX)/kira-dns.service $(SYSTEMD_DIR)/kira-dns.service
	systemctl daemon-reload

	$(INSTALL) -m 755 -d $(RESOLVED_DIR)
	$(INSTALL) -m 644 $(PKG_PREFIX)/kira-resolved.conf $(RESOLVED_DIR)/kira.conf
	-systemctl try-reload-or-restart systemd-resolved.service


.PHONY: uninstall
uninstall:
	rm $(BIN_DIR)/kirad
	rm $(BIN_DIR)/kira-dht
	rm $(BIN_DIR)/kira-dns

	rm $(SYSTEMD_DIR)/kirad.service
	rm $(SYSTEMD_DIR)/kirad@.service
	rm $(SYSTEMD_DIR)/kira-dht.service
	rm $(SYSTEMD_DIR)/kira-dht.socket
	rm $(SYSTEMD_DIR)/kira-dns.service
	systemctl daemon-reload

	rm -f $(RESOLVED_DIR)/kira.conf
	-systemctl try-reload-or-restart systemd-resolved.service


.PHONY: build-image-supervisord build-image-small-k build-image-dns-dht
build-images: build-image-supervisord build-image-small-k build-image-dns-dht

build-image-supervisord:
	docker build -t kirad -f docker/Dockerfile.supervisord .

build-image-small-k:
	docker build -t kirad:small-k -f docker/Dockerfile.supervisord --build-arg FEATURES="small_buckets,format-binrw,varlink" .

build-image-dns-dht: build-image-small-k
	docker build -t kira-dns-dht --build-context kirad:latest=docker-image://kirad:small-k examples/dns-4in6-tunnel-example/base


.PHONY: cargo-%
cargo-%:
	@command -v $* >/dev/null || cargo install $*

.PHONY: build-debian-%
build-debian-%: override PREFIX = /usr
build-debian-%: $(KIRAD_PKG_PREFIX)/kirad.service $(KIRAD_PKG_PREFIX)/kirad@.service $(DHT_PKG_PREFIX)/kira-dht.service $(DNS_PKG_PREFIX)/kira-dns.service
	rustup target add $*-unknown-linux-musl
	cargo build --target $*-unknown-linux-musl --release --package kirad --package kira-dht --package kira-dns

.PHONY: pkg-debian-%
pkg-debian-%: build-debian-% cargo-cargo-deb
	cargo deb --target $*-unknown-linux-musl -p kirad --no-build --no-strip
	cargo deb --target $*-unknown-linux-musl -p kira-dht --no-build --no-strip
	cargo deb --target $*-unknown-linux-musl -p kira-dns --no-build --no-strip


.PHONY: test
test: test-lib test-r2kad test-forwarding test-dht test-dht-core
test-%:
	cargo test --package=kira-$*


.PHONY: jaeger jaeger-clean clean-logs
jaeger:
	docker compose -f tests/jaeger/compose.yaml up --wait

jaeger-clean:
	docker compose -f tests/jaeger/compose.yaml down -v

clean-logs: jaeger-clean
	find -type f -name "k*.log" -delete
