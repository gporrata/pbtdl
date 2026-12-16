BIN := target/release/pbtdl
CARGO_BINDIR := $(HOME)/.cargo/bin
LOCAL_BINDIR := $(HOME)/.local/bin
WRAPPER := pbtdl

ifeq ($(origin BINDIR), undefined)
ifeq ($(origin PREFIX), undefined)
BINDIR :=
else
BINDIR := $(PREFIX)/bin
endif
endif

.PHONY: build install

build:
	cargo build --release

install: build
	dest='$(DESTDIR)'; \
	dir='$(BINDIR)'; \
	if [ -z "$$dir" ]; then \
	  if [ -d '$(CARGO_BINDIR)' ]; then \
	    dir='$(CARGO_BINDIR)'; \
	  else \
	    dir='$(LOCAL_BINDIR)'; \
	    install -d "$$dest$$dir"; \
	  fi; \
	else \
	  install -d "$$dest$$dir"; \
	fi; \
	install -m 755 '$(BIN)' "$$dest$$dir/_pbtdl"; \
	install -m 755 '$(WRAPPER)' "$$dest$$dir/pbtdl"
