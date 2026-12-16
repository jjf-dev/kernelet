.PHONY: all build check render serve clean
all: check build

check: check-layout

.PHONY: check-layout
check-layout:
	python3 tools/check-layout.py

.PHONY: test-benchmark-trends
test-benchmark-trends:
	python3 -m unittest discover -s test/benchmark/trends -p 'test_*.py'

build check render serve clean:
	$(MAKE) -C book $@

# Out-of-tree modules are built with `make module DIR=<dir>` and staged for
# the next `make initramfs` with `make stage-module DIR=<dir>`.

LINUX_VERSION ?= $(strip $(file <linux/version))
RUNKL_COMMANDS := build-runkl-image create-manager stop-manager create-runkl start-runkl run-runkl inspect-runkl rm-runkl
BUILD         ?= $(CURDIR)/.build
LINUX_DIR     ?= $(BUILD)/linux-$(LINUX_VERSION)
LINUX_CACHE   ?= /opt/kernelet/linux/runkl-build
LINUX_SOURCE_CACHE ?= /opt/kernelet/linux
# Any qemu-system-x86_64 with KVM; the one on PATH unless QEMU names another.
QEMU          ?= qemu-system-x86_64

ARCH           ?= x86_64
# Parallel jobs for the Linux and module builds.
JOBS           ?= 8
# How long one boot may take, in seconds, before it is killed and fails. Each
# test sets its own (120 to 300 s); a TIMEOUT given on the command line wins
# over all of them, for a slow host: make test TIMEOUT=600.
TIMEOUT        ?= 120
ifeq ($(origin TIMEOUT),command line)
USER_TIMEOUT := $(TIMEOUT)
endif
# $(call boot_timeout,<the test's own>): the command line's, or the test's.
boot_timeout = $(or $(USER_TIMEOUT),$(1))

BENCHMARK_LINUX_IMAGE ?= /opt/linux_binary_cache/vmlinuz
BENCHMARK_LINUX_FRAGMENT := $(BUILD)/benchmark-linux.config.fragment
ifneq ($(filter-out none,$(BENCHMARK)),)
# Both collectors pass this CPU to all three VMs. Ice Lake has no AMX,
# and vOSTD needs four-level paging and a stable TSC.
ifndef QEMU_CPU
ASTER_QEMU_CPU := Icelake-Server,-pcid,+x2apic,-la57,+invtsc
endif
ASTER_QEMU_MACHINE := q35,kernel-irqchip=split
ASTER_HOST_CPUS := $(or $(SMP),1)
ASTER_HOST_MEMORY ?= 8G
# The outer Linux kernel shares the VM's RAM with the preallocated grant.
ASTER_MEMORY_MIB ?= 4096
# Match the comparator's boot options. The guest has no IBT landing pads.
KERNEL_CMDLINE ?= console=ttyS0 panic=-1 ibt=off mitigations=off hugepages=0 transparent_hugepage=never
FRAGMENT ?= $(BENCHMARK_LINUX_FRAGMENT)
endif
KERNEL_CMDLINE ?= console=ttyS0 panic=-1
FRAGMENT  ?= $(CURDIR)/linux/config.fragment
CONFIG    := $(LINUX_DIR)/.config
BZIMAGE   := $(LINUX_DIR)/arch/x86/boot/bzImage
STAGE     ?= $(BUILD)/stage
INIT      ?= $(BUILD)/init
INITRAMFS ?= $(BUILD)/initramfs.cpio.gz
SERIAL    := $(BUILD)/serial.log

KBUILD := $(MAKE) -C $(LINUX_DIR) ARCH=$(ARCH)

# --- kernelet images ---------------------------------------------
PATCH      := $(sort $(wildcard $(CURDIR)/linux/patches/*.patch))
CARGO      ?= cargo
RUST_TARGET := x86_64-unknown-none
CARGO_DIR  := $(BUILD)/cargo
KLET_KERNEL ?= asterinas
IMAGE_PACKAGE := $(KLET_KERNEL)
IMAGE_PROFILE := release
STATICLIB = $(CARGO_DIR)/$(RUST_TARGET)/$(IMAGE_PROFILE)/lib$(subst -,_,$(IMAGE_PACKAGE)).a
IMAGE_CARGO_CMD := build
ifeq ($(KLET_KERNEL),asterinas)
KERNEL_PROPER_DEP :=
IMAGE_CARGO_CMD := rustc
IMAGE_PACKAGE := aster-core
RELEASE_LTO ?= $(if $(filter-out none,$(BENCHMARK)),1,0)
ifeq ($(RELEASE_LTO),1)
IMAGE_PROFILE := release-lto
endif
IMAGE_BUILD_ARGS := --manifest-path ../Cargo.toml --no-default-features --features kernelet --crate-type staticlib
else ifndef POC_BUILD
$(error use make -C poc for teaching kernels)
endif
IMAGE      := $(BUILD)/$(KLET_KERNEL).image
ENDOVISOR_KO := $(CURDIR)/endovisor/endovisor.ko
# The final PIE link resolves code-relative references before registration.
# Data pointers use per-sandbox R_X86_64_RELATIVE relocations; shared text has none.
# Kernel code uses the same panic API with either strategy. Keep abort as the
# default; unwind additionally emits cleanup paths for catch_unwind and Drop.
KLET_PANIC ?= abort
ifeq ($(filter $(KLET_PANIC),abort unwind),)
$(error KLET_PANIC must be abort or unwind)
endif
KLET_RUSTFLAGS := -C relocation-model=pic -C code-model=small \
                  -C no-redzone=y -C panic=$(KLET_PANIC) -C force-unwind-tables=yes
ifeq ($(KLET_KERNEL),asterinas)
# Match the x86_64 memory-copy optimization enabled by OSDK.
KLET_RUSTFLAGS += -C target-feature=+ermsb
# The guest component registry matches workspace-relative package directories.
KLET_RUSTFLAGS += --remap-path-prefix=$(abspath ..)/kernel=kernel
endif
KLET_BUILD_STD := -Zbuild-std=core,alloc,compiler_builtins \
                  -Zbuild-std-features=compiler-builtins-mem

.PHONY: all linux config initramfs run guest clean-runtime distclean module stage-module
.PHONY: patch image endovisor-module
guest: linux initramfs

# --- the suite and the measurements -------------------------------------

# Each test's whole output goes to .build/test-<name>.out and only its verdict
# lines and the active test are shown; the first failure prints the tail of
# that output. Every test's serial log stays in .build (see each target).
TESTS ?= asterinas-test asterinas-console-test asterinas-command-test runkl-test test-runkl-workflow
SUITE_MAKE ?= $(MAKE)

.PHONY: test
test:
	@mkdir -p $(BUILD)
	@start=$$(date +%s); index=0; \
	for t in $(TESTS); do \
	  index=$$((index + 1)); echo "  RUN     [$$index/$(words $(TESTS))] $$t"; \
	  t0=$$(date +%s); \
	  if $(SUITE_MAKE) --no-print-directory $$t > $(BUILD)/test-$$t.out 2>&1; then \
	    echo "  PASS    $$t ($$(( $$(date +%s) - t0 )) s)"; \
	  else \
	    echo "  FAIL    $$t ($$(( $$(date +%s) - t0 )) s); the end of $(BUILD)/test-$$t.out:"; \
	    tail -40 $(BUILD)/test-$$t.out; \
	    echo "make test: FAIL at $$t"; exit 1; \
	  fi; \
	done; \
	echo "make test: PASS ($(words $(TESTS)) tests, $$(( $$(date +%s) - start )) s)"

# Keep each manager rootfs and its evidence disk separate so rerunning the tests
# cannot accidentally reuse a previous installation. All guest images are local.
.PHONY: runkl-test
runkl-test:
	$(MAKE) -C runkl check test
	@mkdir -p $(BUILD)
	@set -eu; workdir=$$(mktemp -d "$(BUILD)/runkl-test.XXXXXX"); \
	  export RUNKL_MANAGER_BUILD="$$workdir"; \
	  echo "runkl test artifacts: $$workdir"; \
	  runkl/tests/manager/build-kernel.sh; \
	  runkl/tests/manager/prepare-root.sh; \
	  runkl/tests/manager/boot.sh

.PHONY: test-runkl-image-cache
test-runkl-image-cache:
	@python3 runkl/tests/image-cache.py

.PHONY: test-runkl-workflow
.PHONY: test-runkl-kernel-cache
test-runkl-kernel-cache:
	@python3 runkl/tests/manager/test-build-kernel.py

.PHONY: test-runkl-workflow-errors
test-runkl-workflow-errors:
	@python3 runkl/tests/workflow-errors.py

test-runkl-workflow: test-runkl-kernel-cache test-runkl-image-cache test-runkl-workflow-errors
	@python3 runkl/tests/workflow.py

# --- the Linux patch (the carrier hooks)---------------------------------

# Idempotent: a successful reverse dry-run means the patch is already in. The
# stamp makes it run once per change of the patch, not once per target.
PATCH_STAMP := $(LINUX_DIR)/.carrier-hooks-patch

patch: $(PATCH_STAMP)

$(PATCH_STAMP): $(PATCH) $(LINUX_DIR)/Makefile
	@cd $(LINUX_DIR) && \
	 for patch_file in $(PATCH); do \
	 if patch -p1 -R --dry-run --silent --force < "$$patch_file" >/dev/null 2>&1; then \
	   echo "patch: $$patch_file already applied"; \
	 else \
	   patch -p1 --force --silent < "$$patch_file" && echo "patch: $$patch_file applied" || exit 1; \
	 fi; done
	@touch $@

# --- kernel -------------------------------------------------------------

# For a clean checkout, fetch the Linux tarball, unpack it and
# throw the tarball away; `patch` then applies it. The df guard runs only
# before the download and before the first build of the tree, the two steps
# that take the disk (about 1.8 GB between them); once the kernel is built, a
# boot needs only a few megabytes, and no test refuses to run.
LINUX_TARBALL := linux-$(LINUX_VERSION).tar.xz
LINUX_MIRROR  ?= https://cdn.kernel.org/pub/linux/kernel/v6.x
LINUX_URL     := $(LINUX_MIRROR)/$(LINUX_TARBALL)
MIN_FREE_GB   ?= 6

.PHONY: df-guard
df-guard:
	@mkdir -p $(BUILD); \
	 free=$$(df -P -BG $(BUILD) | awk 'NR == 2 { print $$4 }' | tr -dc '0-9'); \
	 echo "free where $(BUILD) is: $${free} GiB (minimum $(MIN_FREE_GB))"; \
	 test "$$free" -ge "$(MIN_FREE_GB)" || \
	   { echo "refusing to continue with less than $(MIN_FREE_GB) GiB free"; exit 1; }

$(LINUX_DIR)/Makefile:
	$(SUITE_MAKE) --no-print-directory df-guard
	@mkdir -p "$(@D)"
	@set -e; \
	 archive="$(LINUX_SOURCE_CACHE)/$(LINUX_TARBALL)"; \
	 if test -f "$$archive"; then \
	   echo "linux: unpacking local source cache"; \
	 else \
	   echo "linux: fetching $(LINUX_URL)"; \
	   archive=$$(mktemp "$(@D)/linux-XXXXXX.tar.xz"); \
	   trap 'rm -f "$$archive"' EXIT; \
	   curl -fL -o "$$archive" "$(LINUX_URL)"; \
	 fi; \
	 tar xf "$$archive" --strip-components=1 -C "$(@D)"
	@test -f "$@" || { echo "unpack failed: no $@"; exit 1; }

.PHONY: source
source: $(LINUX_DIR)/Makefile $(PATCH_STAMP)

# Compare contents as well as timestamps: a different FRAGMENT may be older
# than .config, and a fresh checkout may have newer dates but identical content.
.PHONY: force-linux-config-check
$(LINUX_DIR)/.kernelet-config-request: force-linux-config-check | $(LINUX_DIR)/Makefile
	@sha256sum "$(FRAGMENT)" | cut -d ' ' -f 1 > "$@.new"; \
	 if cmp -s "$@.new" "$@"; then rm "$@.new"; else mv "$@.new" "$@"; fi

# Benchmark builds use the complete configuration from the Asterinas comparator.
$(CONFIG): $(LINUX_DIR)/.kernelet-config-request $(PATCH_STAMP)
ifeq ($(abspath $(FRAGMENT)),$(abspath $(BENCHMARK_LINUX_FRAGMENT)))
	cp "$(FRAGMENT)" "$@"
else
	$(KBUILD) tinyconfig
	cd $(LINUX_DIR) && ARCH=$(ARCH) ./scripts/kconfig/merge_config.sh -m -O . .config $(FRAGMENT)
endif
	$(KBUILD) olddefconfig

config: $(CONFIG)

# `modules` is not redundant next to `modules_prepare`: only it writes the
# tree's Module.symvers, and without that modpost cannot resolve even
# _printk for an out-of-tree module.
.PHONY: linux-build cache-linux check-linux-config
.PHONY: test-linux-cache
test-linux-cache: check-linux-config
	python3 -B linux/test-cache.py

check-linux-config:
	python3 linux/check-config.py

LINUX_CACHE_ARGS = --tree "$(LINUX_DIR)" --cache "$(LINUX_CACHE)" \
    --fragment "$(FRAGMENT)" --patches "$(CURDIR)/linux/patches" \
    --version "$(LINUX_VERSION)" --arch "$(ARCH)"

linux: check-linux-config
	+@if ! python3 linux/cache.py restore $(LINUX_CACHE_ARGS); then \
	  $(SUITE_MAKE) --no-print-directory linux-build; \
	fi

# Publish only after Kbuild has validated the source tree and configuration.
cache-linux: linux
	python3 linux/cache.py publish $(LINUX_CACHE_ARGS)

linux-build: $(PATCH_STAMP) $(CONFIG)
	@test -f $(BZIMAGE) -a -f $(LINUX_DIR)/Module.symvers || \
	  $(SUITE_MAKE) --no-print-directory df-guard
	$(KBUILD) -j$(JOBS) bzImage
	$(KBUILD) -j$(JOBS) modules modules_prepare
	# Kbuild may keep the image when only configuration metadata changed.
	# Avoid repeating a full Kbuild check for every benchmark workload.
	@if test "$(BZIMAGE)" -ot "$(CONFIG)"; then touch -c "$(BZIMAGE)"; fi
	@ls -l $(BZIMAGE)

# The baseline is the Asterinas image itself. Apply the two host requirements
# to its embedded config instead of maintaining a second benchmark config.
# Recheck the image even when a new container supplies an older file.
.PHONY: benchmark-linux-host benchmark-linux-config benchmark-linux-baseline
benchmark-linux-baseline: $(BENCHMARK_LINUX_FRAGMENT)

$(BENCHMARK_LINUX_FRAGMENT): force-linux-config-check $(BENCHMARK_LINUX_IMAGE) | $(LINUX_DIR)/Makefile
	@mkdir -p "$(BUILD)"
	@set -eu; tmp=$$(mktemp "$(BUILD)/.config.XXXXXX"); trap 'rm -f "$$tmp"' EXIT; \
	  "$(LINUX_DIR)/scripts/extract-ikconfig" "$(BENCHMARK_LINUX_IMAGE)" > "$$tmp"; \
	  grep -Fqx "# Linux/x86 $(LINUX_VERSION).0 Kernel Configuration" "$$tmp" || \
	    { echo "Expected the Linux $(LINUX_VERSION).0 x86 benchmark image" >&2; exit 1; }; \
	  "$(LINUX_DIR)/scripts/config" --file "$$tmp" -e KERNELET -d X86_VSYSCALL_EMULATION; \
	  if ! cmp -s "$$tmp" "$@"; then mv "$$tmp" "$@"; fi

benchmark-linux-config:
	$(SUITE_MAKE) config FRAGMENT="$(abspath $(BENCHMARK_LINUX_FRAGMENT))"

benchmark-linux-host:
	$(SUITE_MAKE) linux FRAGMENT="$(abspath $(BENCHMARK_LINUX_FRAGMENT))"

ifeq ($(abspath $(FRAGMENT)),$(abspath $(BENCHMARK_LINUX_FRAGMENT)))
# The cache lookup and configuration fingerprint both read the generated file.
linux $(LINUX_DIR)/.kernelet-config-request: | $(BENCHMARK_LINUX_FRAGMENT)
linux-build $(BZIMAGE) config: | check-benchmark-linux-config
check-benchmark-linux-config: $(CONFIG)
endif

# The build tools report their versions and capabilities through Kconfig.
# An unavailable pahole also hides the already disabled BTF option.
.PHONY: check-benchmark-linux-config
check-benchmark-linux-config:
	@set -eu; changes=$$("$(LINUX_DIR)/scripts/diffconfig" "$(BENCHMARK_LINUX_FRAGMENT)" "$(CONFIG)"); \
	  unexpected=$$(printf '%s\n' "$$changes" | sed -E \
	    -e '/^[-+ ](PAHOLE_VERSION|PAHOLE_HAS_LANG_EXCLUDE|PAHOLE_HAS_SPLIT_BTF) /d' \
	    -e '/^[-+ ](RUSTC_VERSION|RUSTC_LLVM_VERSION) /d' -e '/^-DEBUG_INFO_BTF n$$/d'); \
	  test -z "$$unexpected" || { echo "Unexpected benchmark Kconfig changes" >&2; echo "$$unexpected" >&2; exit 1; }

# --- out-of-tree modules ------------------------------------------------

# make module DIR=endovisor
module:
	@test -n "$(DIR)" || { echo "usage: make module DIR=<dir>"; exit 2; }
	$(KBUILD) -j$(JOBS) M=$(abspath $(DIR)) modules

stage-module: module
	mkdir -p $(STAGE)/modules
	cp $(abspath $(DIR))/*.ko $(STAGE)/modules/

# --- the kernelet image -------------------------------------------------

# Every build is --offline, so that a boot never depends on the network. The
# crates the workspace's Cargo.lock names, and the ones the standard library's
# own build needs, are downloaded once: by `make crates`, or by the first build,
# through the stamp, if the local registry does not have them yet.
ifeq ($(KLET_KERNEL),asterinas)
CRATES_STAMP := $(BUILD)/asterinas-crates.stamp
CRATES_LOCK := ../Cargo.lock
FETCH_MANIFEST := --manifest-path ../Cargo.toml
else
CRATES_STAMP := $(BUILD)/crates.stamp
CRATES_LOCK := Cargo.lock
endif
FETCH_STD    := -Zbuild-std=core,alloc,compiler_builtins --target $(RUST_TARGET)

.PHONY: crates
crates:
	cd $(CURDIR) && $(CARGO) fetch $(FETCH_MANIFEST)
	cd $(CURDIR) && $(CARGO) fetch $(FETCH_MANIFEST) $(FETCH_STD)
	@mkdir -p $(BUILD) && touch $(CRATES_STAMP)

$(CRATES_STAMP): $(CRATES_LOCK)
	@cd $(CURDIR) && \
	 if $(CARGO) fetch $(FETCH_MANIFEST) --offline >/dev/null 2>&1 && \
	    $(CARGO) fetch $(FETCH_MANIFEST) --offline $(FETCH_STD) >/dev/null 2>&1; then \
	   echo "crates: every crate is in the local registry"; \
	 else \
	   echo "crates: downloading what the local registry lacks (once; needs the network)"; \
	   $(CARGO) fetch $(FETCH_MANIFEST) && $(CARGO) fetch $(FETCH_MANIFEST) $(FETCH_STD) || \
	   { echo "crates: the download failed; run make crates where there is a network"; exit 1; }; \
	 fi
	@mkdir -p $(BUILD) && touch $@

CLANG_FORMAT ?= clang-format
.PHONY: check-format check-rust-format check-c-format clippy
check-format: check-rust-format check-c-format

check-rust-format:
	$(CARGO) fmt --all -- --check

check-c-format: SHELL := /bin/bash
check-c-format: .SHELLFLAGS := -eo pipefail -c
check-c-format:
	git ls-files -z -- '*.c' '*.h' | xargs -0 -r $(CLANG_FORMAT) --dry-run --Werror

ifndef POC_BUILD
clippy:
	$(MAKE) -C poc clippy
endif

# vOSTD and the kernel proper form one self-contained PIE (`ET_DYN`) image.
# The linker fixes segment offsets; the endovisor maps shared code and private
# data at those offsets and applies only relative relocations to private pages.
#
# The kernelet-stack size the endovisor's pool hands out (KLET_STACK_SIZE, 256 KiB)
# and the one OSTD's task layer asks for have to be the same number.
KLET_STACK_PAGES := 64
KLET_LINKER_SCRIPT := endovisor/kernelet.lds

# Cargo owns the Rust dependency graph, including build scripts and flags.
# Its archive's mtime changes only when compilation produces a new artifact.
# Workflow commands use IMAGE as opaque container-reference data instead.
ifeq ($(filter $(RUNKL_COMMANDS),$(MAKECMDGOALS)),)
.PHONY: force-image-build
image: $(IMAGE)

$(STATICLIB): force-image-build $(CRATES_STAMP) $(KERNEL_PROPER_DEP)
	cd $(CURDIR) && CARGO_TARGET_DIR=$(CARGO_DIR) RUSTFLAGS="$(KLET_RUSTFLAGS)" \
	  OSTD_TASK_STACK_SIZE_IN_PAGES=$(KLET_STACK_PAGES) \
	  $(CARGO) $(IMAGE_CARGO_CMD) --offline --profile $(IMAGE_PROFILE) $(IMAGE_BUILD_ARGS) -p $(IMAGE_PACKAGE) \
	    --target $(RUST_TARGET) $(KLET_BUILD_STD) || \
	  { echo "image: the build failed; it is --offline, so if a crate is missing, run make crates (once, with a network)"; exit 1; }

# Switching profiles can select an archive older than the current image.
$(IMAGE).link-inputs: force-image-build
	@mkdir -p "$(@D)"
	@set -eu; tmp=$$(mktemp "$@.XXXXXX"); trap 'rm -f "$$tmp"' EXIT; \
	  printf '%s\n' '$(STATICLIB)' '$(KLET_RUSTFLAGS)' '$(IMAGE_BUILD_ARGS)' '$(KLET_STACK_PAGES)' > "$$tmp"; \
	  if ! cmp -s "$$tmp" "$@"; then mv "$$tmp" "$@"; fi

$(IMAGE): $(STATICLIB) $(IMAGE).link-inputs $(KLET_LINKER_SCRIPT) tools/check-image.py $(MAKEFILE_LIST) $(shell command -v ld)
	@set -eu; dir=$$(mktemp -d "$(BUILD)/.link-$(KLET_KERNEL).XXXXXX"); \
	  out="$$dir/$(notdir $(IMAGE))"; trap 'rm -f "$$out"; rmdir "$$dir"' EXIT; \
	  ld -pie --no-dynamic-linker --no-undefined --gc-sections --exclude-libs ALL \
	    --build-id=none -z text -z noexecstack -z max-page-size=0x1000 \
	    -T $(KLET_LINKER_SCRIPT) -u kernelet_entry_table -o "$$out" \
	    --whole-archive $(STATICLIB) --no-whole-archive; \
	  python3 tools/check-image.py "$$out"; \
	  mv -f "$$out" "$(IMAGE)"
endif

# One module for every kernel proper: the images are files of their own.
endovisor-module: $(BZIMAGE)
	$(SUITE_MAKE) module DIR=endovisor
	@echo "endovisor.ko built; it carries no kernelet image"

RT_SRC := endovisor/userspace
SANDBOX_DEPS := $(RT_SRC)/sandbox.c $(RT_SRC)/sandbox.h endovisor/uapi/endovisor.h
RT_CC  := gcc -static -O2 -Wall -Wextra -I endovisor/uapi -I $(RT_SRC)

# --- initramfs ----------------------------------------------------------

# Always repacked: what is staged under .build/stage changes independently
# of init.c.
initramfs: $(INITRAMFS)

# /dev/console has to be a real node in the archive: the kernel opens it
# from the unpacked initramfs to give init its stdio, before init has had a
# chance to mount devtmpfs. The archive is written by the kernel's own
# usr/gen_init_cpio from a list of what is in .build/stage, where a device
# node is one line, so no mknod, and no privilege, is needed: everything in
# the archive is owned by root, whoever builds it.
GEN_INIT_CPIO := $(LINUX_DIR)/usr/gen_init_cpio
INITRAMFS_LIST ?= $(BUILD)/initramfs.list

# Scenarios with a fixed manifest can whitelist files under their stage.
ifdef INITRAMFS_FILES
stage_file_list = find $(INITRAMFS_FILES) -maxdepth 0 -type f -printf 'file /%p $(STAGE)/%p %m 0 0\n'
else
stage_file_list = find . -type f -printf 'file /%P $(STAGE)/%P %m 0 0\n'
endif

$(GEN_INIT_CPIO): $(PATCH_STAMP) | $(BZIMAGE)
	$(KBUILD) usr/gen_init_cpio

.PHONY: $(INITRAMFS)
$(INITRAMFS): tools/linux-init.c $(GEN_INIT_CPIO)
	gcc -static -O2 -Wall -Wextra -o $(INIT) tools/linux-init.c
	mkdir -p $(STAGE)/dev $(STAGE)/proc $(STAGE)/sys $(STAGE)/modules $(STAGE)/tests
	rm -f $(STAGE)/dev/console
	cp $(INIT) $(STAGE)/init
	cd $(STAGE) && { \
	  find . -mindepth 1 -type d -printf 'dir /%P %m 0 0\n'; \
	  echo 'nod /dev/console 0600 0 0 c 5 1'; \
	  $(stage_file_list); \
	} > $(INITRAMFS_LIST)
	$(GEN_INIT_CPIO) $(INITRAMFS_LIST) | gzip -9 > $@
	@ls -l $@

# Guest PID 1 drives the server and the PTY locally. The outer Linux initramfs
# contains a separate archive and diagnostic console for each sandbox.
ASTER_SRC := test/integration/guest
ASTER_FIXTURES := $(BUILD)/aster-guest
ASTER_GUEST_CC ?= $(or $(shell command -v musl-gcc 2>/dev/null),$(firstword $(wildcard /nix/store/*-musl-*/bin/musl-gcc)),$(CC))
ASTER_BUSYBOX ?=
ASTER_STAGE := $(BUILD)/stage-aster-test
ASTER_SERIAL := $(BUILD)/serial-asterinas.log
ASTER_BINS := $(addprefix $(ASTER_FIXTURES)/,init server foreground local-services)

$(ASTER_FIXTURES)/%: $(ASTER_SRC)/%.c $(ASTER_SRC)/test.h
	mkdir -p $(ASTER_FIXTURES)
	$(ASTER_GUEST_CC) -std=gnu11 -static -no-pie -Os -s -Wall -Wextra $< -o $@

$(ASTER_FIXTURES)/init: test/integration/fixture.h

$(BUILD)/run-asterinas: test/integration/run-asterinas.c test/integration/fixture.h $(SANDBOX_DEPS)
	mkdir -p $(BUILD)
	$(RT_CC) -o $@ test/integration/run-asterinas.c $(RT_SRC)/sandbox.c

.PHONY: asterinas-archives stage-asterinas asterinas-test
asterinas-archives: export ASTER_BUSYBOX := $(ASTER_BUSYBOX)
asterinas-archives: $(ASTER_BINS) $(GEN_INIT_CPIO)
	@set -eu; busybox=$$(tools/find-busybox.sh); export busybox; \
	for marker in one two; do \
	  echo "$$marker" > "$(ASTER_FIXTURES)/$$marker.marker"; \
	  printf '%s\n' 'dir /test 0755 0 0' 'dir /bin 0755 0 0' 'dir /proc 0555 0 0' \
	    'file /test/init $(ASTER_FIXTURES)/init 0755 0 0' \
	    'file /bin/server $(ASTER_FIXTURES)/server 0755 0 0' \
	    'file /bin/foreground $(ASTER_FIXTURES)/foreground 0755 0 0' \
	    'file /bin/local-services $(ASTER_FIXTURES)/local-services 0755 0 0' \
	    'file /bin/busybox $${busybox} 0755 0 0' \
	    "file /marker $(ASTER_FIXTURES)/$$marker.marker 0444 0 0" > "$(ASTER_FIXTURES)/$$marker.list"; \
	  $(GEN_INIT_CPIO) "$(ASTER_FIXTURES)/$$marker.list" > "$(ASTER_FIXTURES)/$$marker.cpio"; \
	done

stage-asterinas: endovisor-module asterinas-archives $(BUILD)/run-asterinas
	$(MAKE) image
	mkdir -p $(ASTER_STAGE)/modules $(ASTER_STAGE)/tests
	cp $(ENDOVISOR_KO) $(ASTER_STAGE)/modules/
	printf '%s\n' endovisor.ko > $(ASTER_STAGE)/modules/order
	cp $(BUILD)/asterinas.image $(ASTER_STAGE)/asterinas.image
	cp $(ASTER_FIXTURES)/one.cpio $(ASTER_STAGE)/
	gzip -N -c $(ASTER_FIXTURES)/two.cpio > $(ASTER_STAGE)/two.cpio.gz
	cp $(BUILD)/run-asterinas $(ASTER_STAGE)/tests/10-asterinas

asterinas-test:
	$(MAKE) stage-asterinas
	CARGO="$(CARGO)" test/integration/check-asterinas-backends.sh
	$(MAKE) run QEMU_CPU="$(QEMU_CPU),+invtsc" STAGE=$(ASTER_STAGE) SERIAL=$(ASTER_SERIAL) \
	  INITRAMFS=$(BUILD)/aster-host.cpio.gz INITRAMFS_LIST=$(BUILD)/aster-host.list \
	  INITRAMFS_FILES='init modules/endovisor.ko modules/order asterinas.image one.cpio two.cpio.gz tests/10-asterinas' \
	  TIMEOUT=$(call boot_timeout,240)
	@grep -Exq '(\[[[:space:]]*[0-9]+\.[0-9]+\] )?ASTER-TEST: PASS Asterinas workloads on 1 and 2 vCPUs, isolation and teardown[[:space:]]?' $(ASTER_SERIAL)
	@grep -Exq '(\[[[:space:]]*[0-9]+\.[0-9]+\] )?INIT: /tests/10-asterinas exited 0[[:space:]]?' $(ASTER_SERIAL)
	@grep -Exq '(\[[[:space:]]*[0-9]+\.[0-9]+\] )?kernelet: endovisor unloaded[[:space:]]?' $(ASTER_SERIAL)
	@grep -Exq '(\[[[:space:]]*[0-9]+\.[0-9]+\] )?INIT: done[[:space:]]?' $(ASTER_SERIAL)
	@! grep -Eq 'ASTER-TEST: FAIL|PORT FAIL|panicked at|Kernel panic|BUG:|Oops:' $(ASTER_SERIAL)
	@rc=0; $(call CHECK_UNLOAD,$(ASTER_SERIAL)); exit $$rc

$(BUILD)/launch-asterinas: tools/asterinas/launch-asterinas.c $(SANDBOX_DEPS)
	mkdir -p $(BUILD)
	$(RT_CC) -o $@ tools/asterinas/launch-asterinas.c $(RT_SRC)/sandbox.c -pthread

# Boot the archive produced by the top-level initramfs target inside Asterinas.
# ASTER_INITRAMFS selects an existing archive (plain or gzip) for a repeated run.
ASTER_NATIVE_RUN ?= $(BUILD)/aster-native
ASTER_NATIVE_STAGE := $(ASTER_NATIVE_RUN)/stage
ASTER_NATIVE_SERIAL ?= $(ASTER_NATIVE_RUN)/serial.log
ASTER_NATIVE_IMAGE_DIR := $(abspath $(ASTER_NATIVE_RUN)/image-build)
ASTER_NATIVE_IMAGE := $(ASTER_NATIVE_IMAGE_DIR)/initramfs.cpio$(if $(filter 1,$(INITRAMFS_SKIP_GZIP)),,.gz)
ASTER_NATIVE_ARCHIVE := $(or $(ASTER_INITRAMFS),$(ASTER_NATIVE_IMAGE))
ifeq ($(AUTO_TEST),conformance)
# The eligible gVisor PipeFdCount variants peak at roughly 2.5 GiB.
ifeq ($(CONFORMANCE_TEST_SUITE),gvisor)
ASTER_MEMORY_MIB ?= 3072
ASTER_HOST_MEMORY ?= 6G
else ifeq ($(CONFORMANCE_TEST_SUITE),xfstests)
# The tmpfs short run peaks at 1.37 GiB.
ASTER_MEMORY_MIB ?= 2048
ASTER_HOST_MEMORY ?= 4G
else
ASTER_MEMORY_MIB ?= 1024
ASTER_HOST_MEMORY ?= 3G
endif
endif
ASTER_HOST_CPUS ?= $(or $(filter-out 1,$(SMP)),2)
ASTER_MEMORY_MIB ?= 256
ASTER_HOST_MEMORY ?= 2G
ASTER_NATIVE_CONFIG := $(ASTER_NATIVE_STAGE)/asterinas.conf

.PHONY: asterinas-initramfs stage-asterinas-workload asterinas run-asterinas
asterinas-initramfs:
	mkdir -p "$(ASTER_NATIVE_IMAGE_DIR)"
	+test/build-initramfs.sh $(MAKE) BUILD_DIR="$(ASTER_NATIVE_IMAGE_DIR)" BENCHMARK="$(or $(BENCHMARK),none)" \
	  $(if $(filter regression,$(AUTO_TEST)),ENABLE_REGRESSION_TEST=true) \
	  $(if $(filter conformance,$(AUTO_TEST)),ENABLE_CONFORMANCE_TEST=true) "$(ASTER_NATIVE_IMAGE)"

# A supplied archive is used verbatim. Otherwise build the kernelet test tree.
ifeq ($(strip $(ASTER_INITRAMFS)),)
stage-asterinas-workload: asterinas-initramfs
endif
# Pass workload values through the environment to preserve shell metacharacters in filters.
stage-asterinas-workload: export ASTER_MEMORY_MIB := $(ASTER_MEMORY_MIB)
stage-asterinas-workload:
	@mkdir -p "$(BUILD)" "$(ASTER_NATIVE_STAGE)/modules" "$(ASTER_NATIVE_STAGE)/tests"
	+@flock "$(BUILD)/.native-components.lock" $(MAKE) \
	  IMAGE="$(ASTER_NATIVE_STAGE)/asterinas.image" endovisor-module $(BUILD)/launch-asterinas image
	cp $(ENDOVISOR_KO) "$(ASTER_NATIVE_STAGE)/modules/"
	echo endovisor.ko > "$(ASTER_NATIVE_STAGE)/modules/order"
	cp $(BUILD)/launch-asterinas "$(ASTER_NATIVE_STAGE)/tests/10-native"
	@if ! test "$(ASTER_NATIVE_ARCHIVE)" -ef "$(ASTER_NATIVE_STAGE)/native.cpio"; then \
	  cp --remove-destination --reflink=auto "$(ASTER_NATIVE_ARCHIVE)" "$(ASTER_NATIVE_STAGE)/native.cpio"; \
	fi
	sha256sum "$(ASTER_NATIVE_STAGE)/native.cpio" > "$(ASTER_NATIVE_RUN)/archive.sha256"
	python3 tools/asterinas/run-asterinas.py configure "$(ASTER_NATIVE_CONFIG)" "$(ASTER_NATIVE_ARCHIVE)"
	$(MAKE) initramfs STAGE="$(ASTER_NATIVE_STAGE)" INIT="$(ASTER_NATIVE_RUN)/init" INITRAMFS="$(ASTER_NATIVE_RUN)/host.cpio.gz" \
	  INITRAMFS_LIST="$(ASTER_NATIVE_RUN)/host.list" \
	  INITRAMFS_FILES='init modules/endovisor.ko modules/order asterinas.image native.cpio asterinas.conf tests/10-native'

asterinas:
	@mkdir -p "$(ASTER_NATIVE_RUN)"
	+@flock "$(ASTER_NATIVE_RUN)/.lock" $(MAKE) run-asterinas

run-asterinas: stage-asterinas-workload
	python3 tools/asterinas/run-asterinas.py run "$(ASTER_NATIVE_CONFIG)" "$(ASTER_NATIVE_SERIAL)" \
	  $(call boot_timeout,1800) $(QEMU) -enable-kvm -cpu $(ASTER_QEMU_CPU) \
	  $(if $(ASTER_QEMU_MACHINE),-machine $(ASTER_QEMU_MACHINE)) -smp $(ASTER_HOST_CPUS) -m $(ASTER_HOST_MEMORY) \
	  -display none -no-reboot -monitor none -kernel $(BZIMAGE) -initrd "$(ASTER_NATIVE_RUN)/host.cpio.gz" \
	  -append "$(KERNEL_CMDLINE)" $(QEMU_EXTRA)

# Drive the packaged shell through a PTY and let the normal runner check teardown.
.PHONY: asterinas-console-test
asterinas-console-test:
	$(MAKE) asterinas QEMU="python3 test/integration/test-asterinas-console.py $(QEMU)" \
	  AUTO_TEST=none ASTER_COMMAND= BENCHMARK=none ASTER_NATIVE_RUN="$(BUILD)/asterinas-console-test" \
	  ASTER_NATIVE_SERIAL="$(BUILD)/serial-asterinas-console.log"

# Check that a clean host shutdown still returns a failed guest command to Make.
.PHONY: asterinas-command-test
asterinas-command-test:
	@mkdir -p "$(BUILD)"
	@log="$(BUILD)/asterinas-command.out"; run="$(BUILD)/asterinas-command-test"; \
	  if $(MAKE) asterinas ASTER_COMMAND='exit 7' AUTO_TEST=none BENCHMARK=none \
	        ASTER_NATIVE_RUN="$$run" ASTER_NATIVE_SERIAL="$$run/serial.log" > "$$log" 2>&1; then \
	    cat "$$log"; exit 1; \
	  fi; \
	  grep -F 'Asterinas workload exited 7' "$$log" || { tail -40 "$$log"; exit 1; }; \
	  if grep -Fq 'INIT: done' "$$run/serial.log"; then \
	    echo 'Outer Linux wrote to the workload console'; exit 1; \
	  fi

# A clean end of the sandbox and a clean module unload, in the log $(1): when
# the last carrier died, the endovisor gave back what the kernelet held
# ("sandbox N is gone"); the sandbox was destroyed; the holder, with every
# carrier reaped and every descriptor closed, found the module's reference
# count at 0, read once; init's delete_module succeeded (it prints
# "delete_module endovisor failed" if not); the endovisor printed its counters
# on the way out (kernelet: STATS); init got to the end; and nothing the
# endovisor allocated for the sandbox is left: no heap block, no kernelet
# stack, no carrier record ("0 live" in each count).
CHECK_UNLOAD = \
	if grep -qF 'delete_module endovisor failed' $(1) || \
	   ! grep -qF 'kernelet: STATS' $(1) || ! grep -qF 'INIT: done' $(1); then \
	  echo "  BAD     $$(basename $(1)): the module did not unload cleanly"; rc=1; \
	else echo "  ok      $$(basename $(1)): clean module unload"; fi; \
	if grep -qE 'kernelet: sandbox [0-9]+ is gone: ' $(1); then \
	  echo "  ok      $$(basename $(1)): $$(grep -oE 'sandbox [0-9]+ is gone: .*' $(1) | tail -1 | tr -d '\r')"; \
	else echo "  BAD     $$(basename $(1)): the sandbox's end never gave back what it held"; rc=1; fi; \
	if grep -qE 'kernelet: sandbox [0-9]+ destroyed' $(1); then \
	  echo "  ok      $$(basename $(1)): the sandbox was destroyed"; \
	else echo "  BAD     $$(basename $(1)): the sandbox was never destroyed"; rc=1; fi; \
	if grep -qE ': no carrier left \(module references: 0\)' $(1); then \
	  echo "  ok      $$(basename $(1)): no carrier left, module references 0, once the holder was done"; \
	else echo "  BAD     $$(basename $(1)): $$(grep -oE 'no carrier left.*' $(1) | head -1 | tr -d '\r')"; rc=1; fi; \
	for what in 'heap: [0-9]+ blocks allocated, [0-9]+ freed by the kernelet, [0-9]+ freed at teardown, 0 live' \
	            'kernelet stacks: [0-9]+ made, [0-9]+ returned, 0 live' \
	            'carrier records: [0-9]+ made, [0-9]+ freed, 0 live'; do \
	  if grep -qE "kernelet: $$what" $(1); then \
	    echo "  ok      $$(basename $(1)): $$(grep -oE "$$what" $(1) | head -1)"; \
	  else echo "  BAD     $$(basename $(1)): not $$what: $$(grep -oE "kernelet: $${what%%:*}: .*" $(1) | head -1 | tr -d '\r')"; rc=1; fi; \
	done; \
	if grep -qF 'mem_free call(s) refused' $(1); then \
	  echo "  BAD     $$(basename $(1)): $$(grep -oE 'heap: [0-9]+ mem_free call.*' $(1) | head -1 | tr -d '\r')"; rc=1; fi

# --- boot ---------------------------------------------------------------

# Only builds the kernel if the image is not there at all; an existing
# bzImage is left alone.
$(BZIMAGE): $(PATCH_STAMP) $(CONFIG)
	$(SUITE_MAKE) linux

# A normal boot ends with init powering the guest off, and QEMU then exits 0;
# so does a guest that panics, because panic=-1 reboots at once and
# -no-reboot turns that into an exit, and the checks then find what is
# missing from the log. Any other status fails the boot: 124 is the timeout,
# a guest still running after TIMEOUT seconds; anything else, with no serial
# log, is a QEMU that did not start.
# vOSTD requires four-level paging. Its FPU layout cannot preserve AMX tile state.
KLET_QEMU_CPU_EXCLUSIONS = ,-la57,-amx-tile,-amx-int8,-amx-bf16
QEMU_CPU ?= host
KLET_QEMU_CPU = $(QEMU_CPU)$(KLET_QEMU_CPU_EXCLUSIONS)
ASTER_QEMU_CPU ?= $(KLET_QEMU_CPU),+invtsc

.PHONY: print-qemu-cpu print-asterinas-config
print-qemu-cpu:
	@printf '%s\n' '$(KLET_QEMU_CPU)'

# Both benchmark collectors record the settings used by run-asterinas.
print-asterinas-config:
	@printf '%s\n' '$(ASTER_QEMU_CPU)' '$(ASTER_QEMU_MACHINE)' '$(ASTER_HOST_CPUS)' \
	  '$(ASTER_HOST_MEMORY)' '$(ASTER_MEMORY_MIB)'

run: $(BZIMAGE) $(INITRAMFS)
	rm -f $(SERIAL)
	@echo "booting with $(QEMU): $$($(QEMU) --version 2>&1 | head -1)"
	@echo "booting (timeout $(TIMEOUT)s), serial -> $(SERIAL)"
	@timeout $(TIMEOUT) $(QEMU) \
	  -enable-kvm -cpu $(KLET_QEMU_CPU) -smp 2 -m 512M \
	  -nographic -no-reboot -monitor none \
	  -kernel $(BZIMAGE) -initrd $(INITRAMFS) \
	  -append "$(KERNEL_CMDLINE)" \
	  -serial file:$(SERIAL) $(QEMU_EXTRA) </dev/null; \
	rc=$$?; echo "qemu exit status: $$rc"; \
	if [ $$rc -eq 124 ]; then \
	  echo "run: the guest was still running after $(TIMEOUT) s and was killed; the end of $(SERIAL):"; \
	  tail -20 $(SERIAL); \
	elif [ $$rc -ne 0 ] && [ ! -s $(SERIAL) ]; then \
	  echo "run: $(QEMU) did not start (exit status $$rc). It must be a working"; \
	  echo "     qemu-system-x86_64 with KVM; name another with make QEMU=/path/to/qemu-system-x86_64"; \
	elif [ $$rc -ne 0 ]; then \
	  echo "run: $(QEMU) exited with status $$rc; the end of $(SERIAL):"; tail -20 $(SERIAL); \
	fi; \
	exit $$rc

# --- cleaning -----------------------------------------------------------

clean-runtime:
	rm -rf $(STAGE) $(INIT) $(INITRAMFS) $(SERIAL)
	rm -f $(BUILD)/launch-asterinas
	-$(KBUILD) M=$(CURDIR)/endovisor clean
	rm -f $(BUILD)/*.image
	rm -f $(INITRAMFS_LIST)
	rm -f $(BUILD)/*.log $(BUILD)/*.out
	rm -rf $(CARGO_DIR)

# Also throws away the configured and built kernel.
distclean: clean-runtime
	-$(KBUILD) mrproper

# Pass workload inputs as data. IMAGE also names a kernel build artifact above.
VERBOSE ?= 0
.PHONY: $(RUNKL_COMMANDS)
$(RUNKL_COMMANDS): private export VERBOSE := $(VERBOSE)
$(RUNKL_COMMANDS): private export RUNKL_SOURCE_IMAGE := $(if $(filter command line environment,$(origin IMAGE)),$(value IMAGE))
$(RUNKL_COMMANDS): private export DOCKERFILE := $(value DOCKERFILE)
$(RUNKL_COMMANDS): private export NAME := $(value NAME)
$(RUNKL_COMMANDS): private export RUN_ID := $(value RUN_ID)
$(RUNKL_COMMANDS): private export MANAGER := $(value MANAGER)
$(RUNKL_COMMANDS): private export MANAGER_DAEMON := $(value MANAGER_DAEMON)
$(RUNKL_COMMANDS):
	@python3 runkl/tools/main.py $@
