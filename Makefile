# Build and run Arch Linux on WebAssembly. `make help` lists the targets.
SHELL := /bin/bash
NODE ?= node
PORT ?= 8080

LINUX := build/kernel-dl/linux-7.4
ARCH := build/arch-dl/archlinux-bootstrap-x86_64.tar.zst
XTERM := build/xterm/package
KERNEL := build/kernel/vmlinux
DISK := build/arch.ext4
WASM := target/wasm32-unknown-unknown/release/archwasm.wasm
SITE := dist/disk.json

# fetch URL,FILE,SHA256: the checksum is what makes the download trustworthy.
define fetch
	mkdir -p $(dir $(2))
	curl -fL --retry 3 -o $(2).part $(1)
	echo '$(3)  $(2).part' | sha256sum -c --quiet
	mv $(2).part $(2)
endef

.PHONY: all help download kernel disk wasm site serve run test publish clean
.DELETE_ON_ERROR:

all: site

help:
	@echo 'make            download what is needed and build the site into dist/ and dist-local/'
	@echo 'make serve      build, then serve the site on http://localhost:$(PORT)/ (PORT=...)'
	@echo 'make run        build, then run the machine in this terminal'
	@echo 'make test       unit tests, then both versions of the site in Chromium'
	@echo 'make publish    upload dist/ as a GitHub release, which deploys it (needs gh)'
	@echo 'make clean      remove what was compiled; keeps downloads, the disk image and dist/'
	@echo 'Parts: download kernel disk wasm site.   NODE=/path/to/node picks another Node.'

download: $(LINUX)/Makefile $(ARCH) $(XTERM)/package.json
kernel: $(KERNEL)
disk: $(DISK)
site: $(SITE)

$(LINUX).tar.xz:
	$(call fetch,https://cdn.kernel.org/pub/linux/kernel/v7.x/linux-7.4.tar.xz,$@,59e4a4492710120c2bbbb4308a230137d40e5c3addfda656ef443153f02c5db6)

$(LINUX)/Makefile: | $(LINUX).tar.xz
	tar -xf $(LINUX).tar.xz -C $(dir $(LINUX))

$(ARCH):
	$(call fetch,https://archive.archlinux.org/iso/2026.12.01/archlinux-bootstrap-x86_64.tar.zst,$@,9aae9261f3cbbbec396f73ca0173834f0f451e33679ad753f1a80a0dec7eeb0c)

build/xterm/xterm.tgz:
	$(call fetch,https://registry.npmjs.org/@xterm/xterm/-/xterm-6.0.0.tgz,$@,908e66e04af6c8dc6b00dd3b54de088e2e81e5ed866284fd6c2fb3c2d1c7a3f6)

$(XTERM)/package.json: | build/xterm/xterm.tgz
	tar -xf build/xterm/xterm.tgz -C build/xterm

$(KERNEL): kernel/wasm.config scripts/build-kernel.sh $(LINUX)/Makefile
	scripts/build-kernel.sh
	touch $@

$(DISK): scripts/build-rootfs.sh scripts/mirrorlist $(ARCH)
	scripts/build-rootfs.sh

# Cargo knows what has changed.
wasm:
	scripts/build-wasm.sh
$(WASM): wasm ;

$(SITE): $(WASM) $(KERNEL) $(DISK) $(XTERM)/package.json scripts/build-site.mjs scripts/NOTICE.txt \
		$(addprefix web/,index.html worker.mjs machine.mjs disk.mjs state.mjs offline.js)
	mkdir -p build/tmp
	$(NODE) scripts/build-site.mjs

serve: site
	$(NODE) web/serve.mjs $(PORT)

run: wasm $(KERNEL) $(DISK)
	$(NODE) web/node.mjs

test: site
	cargo test -q --release -p vm
	$(NODE) web/browser-test.mjs
	$(NODE) web/browser-test.mjs --local

publish: site
	scripts/publish.sh

clean:
	rm -rf target build/kernel build/tmp
