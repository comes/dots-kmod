Created by OpenCode, model nexus-fireworks/auto

# dotsfb kernel driver

`dotsfb` is a Linux framebuffer driver, written as a kernel module in Rust
with a thin C ABI shim. It owns a 320x240, 32 bpp display and sends every
changed pixel of that display to the dots WebSocket.

The claimed rectangle is the hub's glass: x 32..351, y 28..267 on the
1000x1000 dots canvas. The driver owns no other canvas pixel.

## What is in this repo

| File | Role |
| --- | --- |
| `src/lib.rs` | `no_std` Rust core: framebuffer diff, repair, WebSocket framing, ping/pong, reconnect |
| `kernel/dots_shim.c` | Kernel ABI glue: `fb_info`, `fb_ops`, socket calls, kthread |
| `kernel/Kbuild` | Module build |
| `Makefile` | Builds the Rust blob, then the module against the running kernel headers |
| `docs/driver.md` | Driver internals, protocol, locking, limits |

The guest image, Docker build, TLS relay, mouse/claim agent and paint app live
in `../dots-vm`. The hub projector lives in `../hub-rs`. The driver expects
the relay at `10.0.2.2:9100`: a plain TCP WebSocket hop. TLS is terminated
outside the kernel.

## Build and load

Build against the exact kernel that loads the module:

```sh
make KDIR=/usr/src/linux-headers-$(uname -r)
```

Requirements: kernel headers with `Module.symvers`, Rust with the
`aarch64-unknown-none` target, `ld`, `objcopy`.

Load:

```sh
insmod kernel/dotsfb.ko
```

The module is unsigned; a kernel without `CONFIG_MODULE_SIG_FORCE` loads it and
is tainted. It must not be built on Docker Desktop's own kernel: that kernel
has `CONFIG_MODVERSIONS` and no matching `Module.symvers`.

## Coordinates and the claim bar

The glass is `(32,28)`, `320x240`. The hub can keep the CRT body with
`HUB_SIMPLE=1`. The input claim bar at `(70,282)`, 80x16, is painted by
`dots-vm/tools/dotsinput.c`; the hub skips that rectangle. The driver does not
touch it, because it is outside the glass.

Driver internals: `docs/driver.md`.
