KDIR ?= /lib/modules/$(shell uname -r)/build
PWD := $(CURDIR)
RUST_TARGET := aarch64-unknown-none
CARGO ?= cargo
LD ?= ld
OBJCOPY ?= objcopy

all: module

rust:
	$(CARGO) build --release --target $(RUST_TARGET)
	$(LD) -r --whole-archive target/$(RUST_TARGET)/release/libdots_core.a --no-whole-archive -o kernel/dots_core_blob.o
	$(OBJCOPY) --remove-section=.llvmbc --remove-section=.llvmcmd kernel/dots_core_blob.o
	printf 'cmd_%s := prebuilt\n' "$(PWD)/kernel/dots_core_blob.o" > kernel/.dots_core_blob.o.cmd

module: rust
	$(MAKE) -C $(KDIR) M=$(PWD)/kernel modules

clean:
	$(MAKE) -C $(KDIR) M=$(PWD)/kernel clean
	rm -f kernel/dots_core_blob.o
	$(CARGO) clean

.PHONY: all rust module clean
