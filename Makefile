.PHONY: all build build-musl dist docker-build install uninstall upgrade test clean --purge uninstall-purge

PREFIX ?= $(HOME)
BINDIR ?= $(PREFIX)/.local/bin
STATEDIR ?= $(PREFIX)/.local/state/jobque
UNITDIR ?= $(PREFIX)/.config/systemd/user
CATALOGDIR ?= $(PREFIX)/.config/jobque/defs
ALLOWEDROOT ?= $(PREFIX)/srv/jobque
DB_PATH ?= $(STATEDIR)/jobque.db
DESTDIR ?=
BUILD ?= target/release
VERSION ?= $(shell awk -F'"' '/^version =/{print $$2; exit}' Cargo.toml)
MUSL_TARGET ?= x86_64-unknown-linux-musl
PURGE ?= 0
# Indirect reference: keeps `make -n` from executing the recursive install.
SUBMAKE = $(MAKE)

all: build

build:
	cargo build --release

# Fully static Linux binary. Requires `musl-gcc` (Debian/Ubuntu: musl-tools;
# Alpine: musl-dev) and `rustup target add $(MUSL_TARGET)`. `make docker-build`
# is the reproducible alternative when the host has no musl toolchain.
build-musl:
	rustup target add $(MUSL_TARGET)
	@command -v musl-gcc >/dev/null 2>&1 || { \
	  echo "build-musl: musl-gcc not found; install musl-tools (or use make docker-build)" >&2; exit 1; }
	CC_x86_64_unknown_linux_musl=musl-gcc \
	  CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C target-feature=+crt-static" \
	  cargo build --release --target $(MUSL_TARGET)

dist: build-musl
	mkdir -p dist
	tar -C target/$(MUSL_TARGET)/release -czf dist/jobque-$(VERSION)-$(MUSL_TARGET).tar.gz jqinit jobqd jobqtop
	cd dist && sha256sum jobque-$(VERSION)-$(MUSL_TARGET).tar.gz > jobque-$(VERSION)-$(MUSL_TARGET).tar.gz.sha256
	@echo "dist/jobque-$(VERSION)-$(MUSL_TARGET).tar.gz"

docker-build:
	docker build -t jobque:$(VERSION) .

test:
	cargo test
	bash tests/e2e.sh
	bash tests/security_e2e.sh
	bash tests/e2e_control.sh
	bash tests/e2e_deps.sh
	python3 tests/tui_pty.py
	python3 tests/tui_header_pty.py
	python3 tests/tui_conformance_pty.py
	python3 tests/tui_defs_pty.py
	python3 tests/tui_attach_pty.py
	python3 tests/tui_control_pty.py
	bash tests/e2e_docker.sh
	bash tests/e2e_user_images.sh
	bash tests/e2e_service.sh
	bash tests/e2e_api.sh

install: build
	install -d $(DESTDIR)$(BINDIR) $(DESTDIR)$(STATEDIR) $(DESTDIR)$(CATALOGDIR) $(DESTDIR)$(ALLOWEDROOT) $(DESTDIR)$(UNITDIR)
	chmod 700 $(DESTDIR)$(STATEDIR) $(DESTDIR)$(CATALOGDIR) $(DESTDIR)$(ALLOWEDROOT)
	install -m 0755 target/release/jqinit target/release/jobqd target/release/jobqtop $(DESTDIR)$(BINDIR)
	rm -f $(DESTDIR)$(BINDIR)/jobqctl   # legacy control CLI; jobqtop owns it now
	$(DESTDIR)$(BINDIR)/jqinit --db $(DESTDIR)$(DB_PATH)
	sed -e 's|@PREFIX@|$(PREFIX)|g' -e 's|@DB_PATH@|$(DB_PATH)|g' \
		-e 's|@SOCKET_PATH@|$(STATEDIR)/jobqd.sock|g' \
		-e 's|@ALLOWED_ROOT@|$(ALLOWEDROOT)|g' \
		-e 's|@CATALOG_DIR@|$(CATALOGDIR)|g' \
		systemd/jobqd.service > $(DESTDIR)$(UNITDIR)/jobqd.service
	@echo "installed; run: systemctl --user daemon-reload && systemctl --user enable --now jobqd"

uninstall:
	rm -f $(DESTDIR)$(BINDIR)/jqinit $(DESTDIR)$(BINDIR)/jobqd $(DESTDIR)$(BINDIR)/jobqtop $(DESTDIR)$(BINDIR)/jobqctl $(DESTDIR)$(UNITDIR)/jobqd.service
	@if [ "$(PURGE)" = "1" ] || echo " $(MAKECMDGOALS) " | grep -q -- " --purge "; then \
	  echo "uninstall: purging DB, catalog and artifacts"; \
	  rm -rf "$(DESTDIR)$(STATEDIR)" "$(DESTDIR)$(CATALOGDIR)" "$(DESTDIR)$(ALLOWEDROOT)"; \
	else \
	  echo "uninstall: DB and catalog kept (PURGE=1 or -- --purge removes them)"; \
	fi

# `make uninstall -- --purge` passes --purge as a goal; make it a valid no-op.
--purge:
	@:

uninstall-purge: PURGE=1
uninstall-purge: uninstall

# Safe update: stop the daemon, back up via the staged jobqtop against the
# staged DB path, install, then (without DESTDIR) restart and wait for a
# healthy service.  DESTDIR staging never touches the live DB or the service.
upgrade: build
	@set -e; \
	active=0; \
	if [ -z "$(DESTDIR)" ] && command -v systemctl >/dev/null 2>&1; then \
	  if systemctl --user is-active --quiet jobqd.service 2>/dev/null; then \
	    echo "upgrade: stopping jobqd (drain)"; systemctl --user stop jobqd.service; active=1; \
	  fi; \
	else \
	  echo "upgrade: DESTDIR staging - service control skipped"; \
	fi; \
	bak=$$($(BUILD)/jobqtop --db "$(DESTDIR)$(DB_PATH)" backup | sed -n 's/^backup: //p'); \
	if [ -z "$$bak" ]; then \
	  echo "upgrade: backup failed - refusing to install over an unbacked-up DB" >&2; exit 1; \
	fi; \
	echo "upgrade: backup at $$bak"; \
	$(SUBMAKE) install DESTDIR=$(DESTDIR); \
	if [ -z "$(DESTDIR)" ] && command -v systemctl >/dev/null 2>&1; then \
	  echo "upgrade: daemon-reload and start jobqd"; \
	  systemctl --user daemon-reload; systemctl --user start jobqd.service; \
	  i=0; \
	  while [ "$$i" -lt 60 ]; do \
	    st=$$(systemctl --user show -p ActiveState --value jobqd.service 2>/dev/null || true); \
	    ts=$$(systemctl --user show -p StatusText --value jobqd.service 2>/dev/null || true); \
	    if [ "$$st" = active ] && [ "$$ts" = running ]; then break; fi; \
	    i=$$((i+1)); sleep 0.5; \
	  done; \
	  st=$$(systemctl --user show -p ActiveState --value jobqd.service 2>/dev/null || true); \
	  ts=$$(systemctl --user show -p StatusText --value jobqd.service 2>/dev/null || true); \
	  if [ "$$st" != active ] || [ "$$ts" != running ]; then \
	    echo "upgrade: jobqd did not become active/running (ActiveState=$$st StatusText=$$ts)" >&2; \
	    echo "upgrade: roll back with: $(BUILD)/jobqtop restore $$bak" >&2; \
	    exit 1; \
	  fi; \
	fi; \
	echo "upgrade: complete (rollback: jobqtop restore $$bak)"

clean:
	cargo clean
