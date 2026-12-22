# SPDX-License-Identifier: LGPL-3.0-or-later
CC ?= cc
CARGO ?= cargo
PYTHON ?= python3
CFLAGS ?= -O2 -Wall -Wextra -Werror
BUILD := build
CHICAGO_DIR ?= third_party/libfprint-goodix-spi/lib/goodix
CHICAGO_SRCS := $(wildcard $(CHICAGO_DIR)/chicago/*.c) $(CHICAGO_DIR)/common/goodix-crc.c
C_SOURCES := fprint/gxfp51b7.c pam/pam_probe.c guest/legacy_load.c kernel/gxfp51b7.c kernel/gxfp51b7_uapi.h kernel/goodix_bios_read.c tests/mock_transport.c tests/replay_test.c

.PHONY: all rust fprint test replay-test fmt fmt-check lint audit check clean kernel
all: rust fprint $(BUILD)/pam_probe

$(BUILD):
	mkdir -p $@

rust: | $(BUILD)
	$(CARGO) build --release --locked
	cp target/release/gxfp51b7 $(BUILD)/gxfp51b7

$(BUILD)/pam_probe: pam/pam_probe.c | $(BUILD)
	$(CC) $(CFLAGS) $< -lpam -o $@

fprint: $(BUILD)/libfprint-gxfp51b7.so

$(BUILD)/libfprint-gxfp51b7.so: fprint/gxfp51b7.c rust | $(BUILD)
	@test -f $(CHICAGO_DIR)/chicago/goodix-chicago-runtime.h || (echo "Missing ChicagoHS submodule; run: git submodule update --init" >&2; exit 1)
	$(CC) $(CFLAGS) -std=c11 -fPIC -ffunction-sections -fdata-sections -I$(CHICAGO_DIR)/chicago -c $< $$(pkg-config --cflags libfprint-2-tod-1 libfprint-2 gio-2.0) -o $(BUILD)/gxfp51b7.o
	$(CC) -O2 -std=c11 -fPIC -ffunction-sections -fdata-sections -I$(CHICAGO_DIR)/chicago -I$(CHICAGO_DIR)/common $$(pkg-config --cflags gio-2.0) -shared $(BUILD)/gxfp51b7.o $(CHICAGO_SRCS) target/release/libgxfp.a -Wl,--gc-sections $$(pkg-config --libs libfprint-2-tod-1 libfprint-2 gio-2.0) -lm -lpthread -ldl -o $@

replay-test: rust | $(BUILD)
	@test -f $(CHICAGO_DIR)/chicago/goodix-chicago-runtime.h || (echo "Missing ChicagoHS submodule; run: git submodule update --init" >&2; exit 1)
	mkdir -p $(BUILD)/test-tod
	$(CC) $(CFLAGS) -std=c11 -fPIC -DGXFP_TEST_MOCK -ffunction-sections -fdata-sections -I$(CHICAGO_DIR)/chicago -c fprint/gxfp51b7.c $$(pkg-config --cflags libfprint-2-tod-1 libfprint-2 gio-2.0) -o $(BUILD)/gxfp51b7-mock.o
	$(CC) $(CFLAGS) -std=c11 -fPIC -c tests/mock_transport.c -o $(BUILD)/mock_transport.o
	$(CC) -O2 -std=c11 -fPIC -ffunction-sections -fdata-sections -I$(CHICAGO_DIR)/chicago -I$(CHICAGO_DIR)/common $$(pkg-config --cflags gio-2.0) -shared $(BUILD)/gxfp51b7-mock.o $(BUILD)/mock_transport.o $(CHICAGO_SRCS) target/release/libgxfp.a -Wl,--wrap=gxfp_prepare -Wl,--wrap=gxfp_acquire -Wl,--gc-sections $$(pkg-config --libs libfprint-2-tod-1 libfprint-2 gio-2.0) -lm -lpthread -ldl -o $(BUILD)/test-tod/libfprint-gxfp51b7.so
	$(CC) $(CFLAGS) -std=c11 tests/replay_test.c $$(pkg-config --cflags --libs libfprint-2 gio-2.0) -o $(BUILD)/replay_test
	FP_TOD_DRIVERS_DIR=$(CURDIR)/$(BUILD)/test-tod $(BUILD)/replay_test

test: all replay-test
	$(CARGO) test --locked
	$(PYTHON) -c "import ctypes; lib = ctypes.CDLL('$(BUILD)/libfprint-gxfp51b7.so'); assert lib.fpi_tod_shared_driver_get_type() != 0"

fmt:
	ruff format tools
	$(CARGO) fmt
	clang-format -i $(C_SOURCES)

fmt-check:
	ruff format --check tools
	$(CARGO) fmt -- --check
	clang-format --dry-run --Werror $(C_SOURCES)

lint:
	$(CARGO) clippy --all-targets --locked -- -D warnings
	ruff check tools

audit:
	$(CARGO) audit --deny warnings

check: test fmt-check lint
	RUSTDOCFLAGS="-D warnings" $(CARGO) doc --no-deps --locked
	$(PYTHON) -m compileall -q tools
	bash -n guest/bootstrap.sh guest/build-microvm.sh data/gxfp51b7-sleep packaging/arch/PKGBUILD

kernel:
	$(MAKE) -C /lib/modules/$$(uname -r)/build M=$$(pwd)/kernel modules

clean:
	rm -rf $(BUILD)
	$(CARGO) clean
	find tools -type d -name __pycache__ -exec rm -rf {} +
	$(MAKE) -C guest clean
	find kernel -maxdepth 1 -type f \( -name '*.o' -o -name '*.ko' -o -name '*.mod' -o -name '*.mod.c' -o -name '.*.cmd' -o -name Module.symvers -o -name modules.order \) -delete
