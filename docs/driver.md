Created by OpenCode, model nexus-fireworks/auto

# dotsfb kernel driver

## 1. Purpose

`dotsfb` is a Linux framebuffer driver. It creates a 320x240 display device and
sends every changed pixel to the dots canvas at `wss://dots.spatie.be/ws/rgb`.
It owns the same rectangle as the dots-hub projector: x 32..351, y 28..267 on
the 1000x1000 canvas. It is a virtual display: the scanout memory goes to the
network instead of a monitor.

There is no hub and no projector process. After boot, pixels go from the
framebuffer to the TCP socket inside the kernel. A small early-boot helper
performs the TLS handshake and installs kTLS keys. It does not touch pixels.

## 2. Files

| File | Role |
| --- | --- |
| `kernel/dots_shim.c` | Kernel ABI glue: `fb_info`, `fb_ops`, misc device, socket calls |
| `src/lib.rs` | `no_std` Rust core: diff, batching, WebSocket, ping/pong |
| `tools/dotslink.c` | One-shot TLS and WebSocket upgrade helper |
| `../dots-vm/tools/fbdemo.c` | Test pattern writer for `/dev/fb0` |
| `../dots-vm/guest/init` | Initramfs init: network, modules, helper, optional rootfs |
| `../dots-vm/guest/build.sh` | Builds module, tools and initramfs |
| `../dots-vm/guest/rootfs.sh` | Builds the Debian arm64 rootfs with Xorg and LXDE |
| `../dots-vm/docker/Dockerfile` | Build and run environment |
| `../dots-vm/docker/entrypoint.sh` | Boots the guest with QEMU |

The split is deliberate. Kernel data structures such as `struct module`,
`struct fb_info`, `struct fb_ops` and `struct msghdr` stay in C. All protocol
and pixel code is Rust.

## 3. Device model

- Name: `dotsfb`, class `graphics`, node `/dev/fb0`.
- Resolution: 320x240, 32 bits per pixel, XRGB8888 little endian
  (`0x00RRGGBB`). The alpha byte is ignored.
- Line length: 1280 bytes. Total: 307,200 bytes.
- `fix.type` is `FB_TYPE_PACKED_PIXELS`, `fix.visual` is
  `FB_VISUAL_TRUECOLOR`, `fix.accel` is `FB_ACCEL_NONE`.
- The frame memory comes from `alloc_pages_exact()` with `__GFP_ZERO`. It is
  physically contiguous, so `mmap()` can use `remap_pfn_range()`.
- `info->screen_buffer` and `info->screen_base` point to that memory.
  `FBINFO_VIRTFB` is set. `fix.smem_start` stays zero; `dots_mmap()` does not
  use it.
- `dots_mmap()` checks the offset and length against 307,200 bytes and maps
  the pages with `remap_pfn_range()`.
- Drawing helpers are the generic ones: `sys_fillrect`, `sys_copyarea`,
  `sys_imageblit`. `fbcon` uses them for console text. `fb_sys_read` and
  `fb_sys_write` serve `read()` and `write()` on `/dev/fb0`.
- The palette callback fills a 16-entry pseudo palette. Truecolor output does
  not use it.

The driver supports `mmap()` and `write()`. Xorg's `fbdev` driver needs
`mmap()`, so a refused mapping blocks any X server.

## 4. Pixel path

State:

- `LAST[230400]`: RGB24 copy of the frame last sent.
- `BATCH[6144]`: one WebSocket payload under construction.
- `TX[6152]`: frame header plus payload for one send.
- `RX[16384]`: receive chunk.
- `PARSER`: WebSocket frame parser state.

A kernel thread named `dotsfb` runs this loop:

1. Stop if `kthread_should_stop()` is set.
2. If a socket is adopted, drain the receive queue.
3. On the first tick with a socket, set `force`.
4. If a socket is adopted, call `send_frame(force)`.
5. Sleep 50 ms with `msleep()`.

`send_frame()` reads the framebuffer with `read_volatile()`, converts each
32-bit word to RGB, and compares it with `LAST`. A changed pixel becomes six
bytes:

| Bytes | Meaning |
| --- | --- |
| 0..3 | canvas index, 24-bit little endian: `(28 + y) * 1000 + (32 + x)` |
| 3..6 | red, green, blue |

The payload flushes at 6144 bytes, which is 1024 pixels and the server's
`max_message_size`. Larger frames become several batches. A full frame is 75
batches. Batches are not atomic: other clients can see a partial frame.

`force` sends every pixel and rewrites `LAST`. It is set on the first tick
after a socket is adopted and every 400 ticks (20 s). The 20 s repaint matches
the hub's `HUB_REFRESH_S` default.

The driver also replies to overwrites immediately. The server broadcasts every
accepted batch. The receive parser compares each reported pixel inside the
claimed rectangle with `LAST`; a mismatch sets `DIRTY[pixel]`. The next scan
resends that pixel even when the framebuffer did not change. This is the same
repair idea as the hub, at the same 20 fps scan rate.

If a full repaint or a long echo burst makes the kTLS receive path return
`-EIO`, the next send fails and the socket is dropped. A supervisor in the root
filesystem asks the module for its state through `/dev/dotsnet` and
re-handshakes. The module forces a full repaint on the new socket.

The driver does not lock the framebuffer. `fbcon`, Xorg and `mmap()` writers
can change words during the scan. The read is volatile, so a pixel is either
old or new, not a compiler-cached value. A torn 32-bit word is not possible on
arm64 for aligned words. A torn frame is possible and is expected.

## 5. WebSocket client

Client frames:

- FIN and binary opcode: first byte `0x82`. A pong uses `0x8A`.
- Length 0..125: second byte `0x80 | length`, then four zero mask bytes. The
  header is six bytes.
- Length 126..65535: second byte `0xFE`, two length bytes big endian, four
  zero mask bytes. The header is eight bytes.
- The mask key is zero, so the payload is sent unchanged. RFC 6455 allows any
  mask value, including zero.

Receive parser states:

| State | Action |
| --- | --- |
| `HEAD0` | Read the opcode and FIN bit |
| `HEAD1` | Read mask flag and 7-bit length |
| `LEN16` | Read 2 length bytes |
| `LEN64` | Read 8 length bytes |
| `MASK` | Read 4 mask bytes |
| `PAYLOAD` | Skip the payload, or collect a ping payload up to 125 bytes |

A completed ping sends a pong with the same payload. A close frame is ignored.
Binary, text, identity and presence frames are discarded. The server sends a
3,000,001-byte snapshot on connect; the parser skips it in bulk. `drain()` reads
at most 32 chunks of 16 KB per tick, and `send_frame()` calls `drain()` after
each 6144-byte batch. This keeps the receive window open while the server
echoes the sent pixels back. Without it, both TCP windows fill and the
connection stalls.

The driver does not store the server snapshot. It rewrites the whole area from
its own framebuffer every 20 s.

## 6. Socket and TLS

The kernel does not terminate TLS. A userspace relay, `dotsrelay`, owns the
TLS session to `wss://dots.spatie.be/ws/rgb` and listens on
`127.0.0.1:9100`. It forwards plain bytes in both directions and does not
parse WebSocket frames or pixels.

`dots_net_connect()` creates a kernel TCP socket with `sock_create_kern()`,
connects to `127.0.0.1:9100` with `kernel_connect()`, swaps it into
`dots_sock`, and increments `dots_gen`. The kthread retries the connect every
2 s while no socket is present. `dots_gen` changes on every connect; the Rust
thread forces a full repaint when it changes.

`dots_net_send()` and `dots_net_recv()` call `kernel_sendmsg()` and
`kernel_recvmsg()` on that plain socket. A send error clears the socket; the
next retry builds a new one. There is no `sockfd_lookup`, no fd handover and no
kTLS.

The relay connects with OpenSSL, verifies the certificate against
`/etc/ssl/certs/ca-certificates.crt`, checks the host name, sends the
WebSocket upgrade, and reads the `101` response. Any bytes after the response
headers are forwarded to the kernel when it connects. It then polls both
directions until either side closes, and repeats.

`dotsrelay` runs from the root filesystem under a restart wrapper. The relay's
own loop also reconnects, so a server close and a relay crash both recover.

## 7. Locking and context

`dots_net_lock` is a mutex. It protects `dots_sock` and serialises
`kernel_sendmsg()`, `kernel_recvmsg()`, adoption and release. The kernel thread
is the only caller of send and receive. The ioctl runs in process context.

`kernel_sendmsg()` on the blocking socket can sleep inside the mutex. That is
intended: the thread has no other work and a partial send must continue.

The framebuffer is not locked. Writers are `fbcon` (console lock), Xorg through
`mmap()`, and any process with access to `/dev/fb0`. The scan uses
`read_volatile()` and accepts a mixed frame.

The receive path uses `MSG_DONTWAIT`. `-EAGAIN` ends the drain for this tick.
Other errors are logged once per error value and ignored. End of file (0) is
ignored as well; a later send fails and drops the socket.

A send result of zero or less drops the socket. `dots_net_drop()` clears
`dots_sock` and releases the socket. There is no reconnect: the helper runs
once at boot. After a drop, the driver stops sending until the guest reboots.

The panic handler logs `panic` and spins. A panic in the core freezes the
kernel thread, not the machine.

## 8. Module life cycle

`dots_init()`:

1. Allocates the frame with `alloc_pages_exact()`.
2. Allocates `fb_info` with `framebuffer_alloc()`.
3. Fills `fix`, `var`, the palette and `fb_ops`.
4. Calls `fb_alloc_cmap()`.
5. Calls `register_framebuffer()`. `fbcon` can bind at this point.
6. Registers `/dev/dotsnet`.
7. Starts the `dotsfb` kthread.

`dots_exit()` stops the thread with `kthread_stop()`, drops the socket,
unregisters the misc device and the framebuffer, releases the colour map,
releases `fb_info` and frees the pages. `CONFIG_MODULE_UNLOAD` is enabled in
the guest kernel.

The module has no parameters. The canvas position and size are compile-time
constants in `src/lib.rs` and `kernel/dots_shim.c`.

## 9. Build

Two build products are linked into one module:

1. The C shim is compiled by Kbuild against the running kernel's headers.
2. The Rust core is a `staticlib` for `aarch64-unknown-none`. `ld -r
   --whole-archive` turns it into `dots_core_blob.o`. `objcopy` removes the
   `.llvmbc` and `.llvmcmd` sections. An empty `.dots_core_blob.o.cmd` file
   satisfies Kbuild's prebuilt-object check.
3. Kbuild links `dotsfb.ko`, runs modpost against the kernel's
   `Module.symvers`, and records the module ABI.

The module must be built against the exact kernel that loads it. Docker
Desktop's kernel cannot load it: that kernel has `CONFIG_MODVERSIONS=y` and no
`Module.symvers`, so the symbol CRCs cannot match. The guest therefore boots a
Debian kernel and uses the matching Debian headers.

## 10. Boot sequence

1. Kernel starts the initramfs `/init`.
2. `proc`, `sysfs` and `devtmpfs` are mounted.
3. `virtio_net`, `virtio_blk`, `ext4` and the crypto modules load.
4. `eth0` gets `10.0.2.15/24`, gateway `10.0.2.2`, DNS `10.0.2.3`.
5. `dotsfb.ko` loads. `fbcon` switches to the 320x240 device.
6. `dotslink` performs TLS and the upgrade, then adopts the socket.
7. If `/dev/vda` exists, the initramfs mounts it, moves `proc`, `sys` and
   `dev`, and runs `switch_root`. The rootfs starts Xorg on `/dev/fb0`.
8. Without a disk, the initramfs shows the console on tty1.

The network is up before the display driver. This is the "as early as
possible" requirement.

## 11. Constants

| Name | Value | Meaning |
| --- | --- | --- |
| `FB_W`, `FB_H` | 320, 240 | framebuffer size |
| `SCREEN_X`, `SCREEN_Y` | 32, 28 | canvas offset |
| `CANVAS_W` | 1000 | canvas width |
| `MAX_BATCH` | 6144 | bytes per WebSocket message |
| `TICK_MS` | 50 | scan period, 20 fps |
| `REFRESH_TICKS` | 400 | full repaint every 20 s |
| `RX_CHUNK` | 16384 | receive buffer |

## 12. Known limits

- Framebuffer only. There is no DRM/KMS device, so Wayland and Weston cannot
  use it. Xorg's `fbdev` driver can.
- TLS is terminated by the userspace relay, not by the kernel.
- TLS 1.2 only, AES-128-GCM.
- The module is unsigned. The guest kernel is tainted.
- The screen is fixed at 320x240. Scaling, panning and multiple modes are not
  implemented.
- The full frame is sent as 75 messages. There is no atomic frame update.
- The ioctl accepts any stream socket from a process that can open
  `/dev/dotsnet`. The misc device defaults to root-only access.
- The 20 s repaint rewrites all 76,800 pixels. On a slow link this is about
  460 KB per 20 s.

## 13. Test points

- `dmesg | grep dotsfb` shows the framebuffer registration and the thread.
- `dotslink` prints `TLS ... with kTLS` and `socket adopted`.
- The canvas changes at (32,28) when the framebuffer changes.
- `cat /sys/class/graphics/fb0/virtual_size` reports `320,240`.
- A ping from the server gets a pong: the connection survives longer than the
  server's 20 s pong timeout.
- `fbdemo` writes a pattern with `write()` or `mmap()`.
- Xorg's `fbdev` driver starts against `/dev/fb0` after `mmap()` support.
