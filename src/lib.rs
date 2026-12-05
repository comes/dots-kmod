// dotsfb core: pixel diffing and the WebSocket client, no_std Rust.
//
// The kernel part is a 320x240 framebuffer. Every 50 ms this code compares the
// framebuffer with the last sent RGB image and sends changed pixels as
// binary WebSocket batches to the dots server. The socket is adopted from an
// early-boot userspace helper that only performed the TLS handshake (kTLS);
// no pixel byte passes through userspace.

#![no_std]

use core::ffi::c_void;
use core::panic::PanicInfo;
use core::ptr::addr_of_mut;

const FB_W: usize = 320;
const FB_H: usize = 240;
const SCREEN_X: u32 = 32;
const SCREEN_Y: u32 = 28;
const CANVAS_W: u32 = 1000;

const PIXELS: usize = FB_W * FB_H;
const RGB_LEN: usize = PIXELS * 3;
const MAX_BATCH: usize = 6144; // 1024 pixels, the server limit
const TX_MAX: usize = MAX_BATCH + 8;
const RX_CHUNK: usize = 16384;
const TICK_MS: u32 = 50;
const REFRESH_TICKS: u32 = 400; // 20 s, same cadence as the hub

extern "C" {
    fn dots_fb_ptr() -> *mut u32;
    fn dots_net_connect() -> i32;
    fn dots_net_ready() -> i32;
    fn dots_net_gen() -> i32;
    fn dots_net_send(buf: *const u8, len: usize) -> i32;
    fn dots_net_recv(buf: *mut u8, len: usize) -> i32;
    fn dots_net_drop();
    fn dots_should_stop() -> i32;
    fn dots_msleep(ms: u32);
    fn dots_log(msg: *const u8, len: usize);
}

fn log(msg: &[u8]) {
    unsafe { dots_log(msg.as_ptr(), msg.len()) }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    log(b"panic");
    loop {}
}

static mut LAST: [u8; RGB_LEN] = [0; RGB_LEN];
static mut BATCH: [u8; MAX_BATCH] = [0; MAX_BATCH];
static mut TX: [u8; TX_MAX] = [0; TX_MAX];
static mut RX: [u8; RX_CHUNK] = [0; RX_CHUNK];
static mut PARSER: Parser = Parser::new();
static mut RX_ERROR: i32 = 0;
static mut CONNECT_ERR: i32 = 0;
static mut DIRTY: [u8; PIXELS] = [0; PIXELS];

// A pixel the server reports that differs from LAST was overwritten by
// another client. Mark it for the next scan; this is the hub's repair loop.
fn on_server_pixel(idx: u32, r: u8, g: u8, b: u8) {
    if idx >= CANVAS_W * 1000 {
        return;
    }
    let cx = idx % CANVAS_W;
    let cy = idx / CANVAS_W;
    if cx < SCREEN_X || cy < SCREEN_Y {
        return;
    }
    let x = cx - SCREEN_X;
    let y = cy - SCREEN_Y;
    if x >= FB_W as u32 || y >= FB_H as u32 {
        return;
    }
    let off = (y as usize) * FB_W + (x as usize);
    unsafe {
        let last = &mut *addr_of_mut!(LAST);
        let li = off * 3;
        if last[li] != r || last[li + 1] != g || last[li + 2] != b {
            (*addr_of_mut!(DIRTY))[off] = 1;
        }
    }
}

fn on_snapshot_pixel(p: u64, r: u8, g: u8, b: u8) {
    if p >= (CANVAS_W as u64) * 1000 {
        return;
    }
    on_server_pixel(p as u32, r, g, b);
}

const ST_HEAD0: u8 = 0;
const ST_HEAD1: u8 = 1;
const ST_LEN16: u8 = 2;
const ST_LEN64: u8 = 3;
const ST_MASK: u8 = 4;
const ST_PAYLOAD: u8 = 5;

struct Parser {
    state: u8,
    op: u8,
    len7: u8,
    masked: bool,
    len: u64,
    acc: u64,
    acount: u8,
    mask: [u8; 4],
    midx: u8,
    pay: [u8; 130],
    n: usize,
    left: u64,
    bin_type: u8,
    bin: [u8; MAX_BATCH],
    bin_n: usize,
    snap_x: u64,
    carry: [u8; 3],
    carry_n: usize,
}

impl Parser {
    const fn new() -> Self {
        Self {
            state: ST_HEAD0,
            op: 0,
            len7: 0,
            masked: false,
            len: 0,
            acc: 0,
            acount: 0,
            mask: [0; 4],
            midx: 0,
            pay: [0; 130],
            n: 0,
            left: 0,
            bin_type: 0xff,
            bin: [0; MAX_BATCH],
            bin_n: 0,
            snap_x: 0,
            carry: [0; 3],
            carry_n: 0,
        }
    }

    fn reset(&mut self) {
        self.state = ST_HEAD0;
        self.acount = 0;
        self.acc = 0;
        self.n = 0;
        self.midx = 0;
        self.left = 0;
        self.bin_type = 0xff;
        self.bin_n = 0;
        self.snap_x = 0;
        self.carry_n = 0;
    }

    fn begin_payload(&mut self) {
        self.n = 0;
        self.left = self.len;
        self.state = ST_PAYLOAD;
        self.bin_type = 0xff;
        self.bin_n = 0;
        self.snap_x = 0;
        self.carry_n = 0;
        if self.len == 0 {
            self.finish();
        }
    }

    fn finish(&mut self) {
        if self.op == 0x2 && self.bin_type == 1 {
            let mut i = 0usize;
            while i + 6 <= self.bin_n {
                let idx = (self.bin[i] as u32)
                    | ((self.bin[i + 1] as u32) << 8)
                    | ((self.bin[i + 2] as u32) << 16);
                on_server_pixel(idx, self.bin[i + 3], self.bin[i + 4], self.bin[i + 5]);
                i += 6;
            }
        }
        if self.op == 0x9 {
            let n = self.n;
            let mut pong = [0u8; 130];
            pong[..n].copy_from_slice(&self.pay[..n]);
            unsafe {
                ws_send(0xA, &pong[..n]);
            }
        }
        self.reset();
    }

    unsafe fn feed(&mut self, data: &[u8]) {
        let mut i = 0usize;
        while i < data.len() {
            if self.state == ST_PAYLOAD {
                let take = core::cmp::min(self.left as usize, data.len() - i);
                if self.op == 0x2 {
                    let mut k = 0usize;
                    while k < take {
                        if self.bin_type == 0xff {
                            self.bin_type = data[i + k];
                            k += 1;
                            continue;
                        }
                        match self.bin_type {
                            0 => {
                                while k < take {
                                    self.carry[self.carry_n] = data[i + k];
                                    self.carry_n += 1;
                                    k += 1;
                                    if self.carry_n == 3 {
                                        on_snapshot_pixel(
                                            self.snap_x,
                                            self.carry[0],
                                            self.carry[1],
                                            self.carry[2],
                                        );
                                        self.snap_x += 1;
                                        self.carry_n = 0;
                                    }
                                }
                            }
                            1 => {
                                while k < take && self.bin_n < MAX_BATCH {
                                    self.bin[self.bin_n] = data[i + k];
                                    self.bin_n += 1;
                                    k += 1;
                                }
                                k = take;
                            }
                            _ => k = take,
                        }
                    }
                    i += take;
                    self.left -= take as u64;
                    if self.left == 0 {
                        self.finish();
                    }
                    continue;
                }
                if self.op == 0x9 {
                    for k in 0..take {
                        let mut b = data[i + k];
                        if self.masked {
                            b ^= self.mask[(self.midx as usize + k) & 3];
                        }
                        if self.n < 125 {
                            self.pay[self.n] = b;
                            self.n += 1;
                        }
                    }
                    self.midx = self.midx.wrapping_add(take as u8);
                }
                i += take;
                self.left -= take as u64;
                if self.left == 0 {
                    self.finish();
                }
                continue;
            }

            let b = data[i];
            i += 1;
            match self.state {
                ST_HEAD0 => {
                    self.op = b & 0x0f;
                    self.state = ST_HEAD1;
                }
                ST_HEAD1 => {
                    self.masked = b & 0x80 != 0;
                    self.len7 = b & 0x7f;
                    if self.len7 == 126 {
                        self.state = ST_LEN16;
                        self.acc = 0;
                        self.acount = 0;
                    } else if self.len7 == 127 {
                        self.state = ST_LEN64;
                        self.acc = 0;
                        self.acount = 0;
                    } else {
                        self.len = self.len7 as u64;
                        if self.masked {
                            self.state = ST_MASK;
                            self.acount = 0;
                        } else {
                            self.begin_payload();
                        }
                    }
                }
                ST_LEN16 => {
                    self.acc = (self.acc << 8) | b as u64;
                    self.acount += 1;
                    if self.acount == 2 {
                        self.len = self.acc;
                        if self.masked {
                            self.state = ST_MASK;
                            self.acount = 0;
                        } else {
                            self.begin_payload();
                        }
                    }
                }
                ST_LEN64 => {
                    self.acc = (self.acc << 8) | b as u64;
                    self.acount += 1;
                    if self.acount == 8 {
                        self.len = self.acc;
                        if self.masked {
                            self.state = ST_MASK;
                            self.acount = 0;
                        } else {
                            self.begin_payload();
                        }
                    }
                }
                ST_MASK => {
                    self.mask[self.acount as usize] = b;
                    self.acount += 1;
                    if self.acount == 4 {
                        self.begin_payload();
                    }
                }
                _ => self.reset(),
            }
        }
    }
}

unsafe fn send_all(buf: &[u8]) -> bool {
    let mut off = 0usize;
    while off < buf.len() {
        let n = dots_net_send(buf.as_ptr().add(off), buf.len() - off);
        if n <= 0 {
            log(b"send failed, dropping socket");
            dots_net_drop();
            return false;
        }
        off += n as usize;
    }
    true
}

// Client frames are masked. A zero mask key makes masking a no-op.
unsafe fn ws_send(op: u8, payload: &[u8]) -> bool {
    let tx = &mut *addr_of_mut!(TX);
    let n = payload.len();
    let hdr;
    if n < 126 {
        tx[0] = 0x80 | op;
        tx[1] = 0x80 | (n as u8);
        tx[2] = 0;
        tx[3] = 0;
        tx[4] = 0;
        tx[5] = 0;
        hdr = 6;
    } else {
        tx[0] = 0x80 | op;
        tx[1] = 0x80 | 126;
        tx[2] = (n >> 8) as u8;
        tx[3] = n as u8;
        tx[4] = 0;
        tx[5] = 0;
        tx[6] = 0;
        tx[7] = 0;
        hdr = 8;
    }
    tx[hdr..hdr + n].copy_from_slice(payload);
    send_all(&tx[..hdr + n])
}

unsafe fn drain() {
    let rx = &mut *addr_of_mut!(RX);
    let parser = &mut *addr_of_mut!(PARSER);
    let mut rounds = 0;
    while rounds < 32 {
        let n = dots_net_recv(rx.as_mut_ptr(), rx.len());
        if n == -11 {
            break; // EAGAIN
        }
        if n <= 0 {
            if n != -11 && n != -107 {
                let last = &mut *addr_of_mut!(RX_ERROR);
                if *last != n {
                    *last = n;
                    log(b"recv error ignored");
                }
            }
            break;
        }
        parser.feed(&rx[..n as usize]);
        rounds += 1;
    }
}

unsafe fn send_frame(force: bool) {
    let fb = dots_fb_ptr() as *const u32;
    if fb.is_null() {
        return;
    }
    let last = &mut *addr_of_mut!(LAST);
    let batch = &mut *addr_of_mut!(BATCH);
    let mut n = 0usize;

    for y in 0..FB_H {
        for x in 0..FB_W {
            let off = y * FB_W + x;
            let p = core::ptr::read_volatile(fb.add(off));
            let r = ((p >> 16) & 0xff) as u8;
            let g = ((p >> 8) & 0xff) as u8;
            let b = (p & 0xff) as u8;
            let li = off * 3;
            let dirty = unsafe { (*addr_of_mut!(DIRTY))[off] };
            if !force && dirty == 0 && last[li] == r && last[li + 1] == g && last[li + 2] == b {
                continue;
            }
            last[li] = r;
            last[li + 1] = g;
            last[li + 2] = b;
            unsafe { (*addr_of_mut!(DIRTY))[off] = 0; }

            let idx = (SCREEN_Y + y as u32) * CANVAS_W + (SCREEN_X + x as u32);
            batch[n] = (idx & 0xff) as u8;
            batch[n + 1] = ((idx >> 8) & 0xff) as u8;
            batch[n + 2] = ((idx >> 16) & 0xff) as u8;
            batch[n + 3] = r;
            batch[n + 4] = g;
            batch[n + 5] = b;
            n += 6;
            if n == MAX_BATCH {
                if !ws_send(0x2, &batch[..n]) {
                    return;
                }
                n = 0;
                // The server echoes our pixels back; keep the receive queue
                // moving so neither side blocks on a full TCP window.
                drain();
                if force {
                    dots_msleep(2);
                }
            }
        }
    }
    if n > 0 {
        ws_send(0x2, &batch[..n]);
    }
}

#[no_mangle]
pub extern "C" fn dots_core_thread(_arg: *mut c_void) -> i32 {
    log(b"core thread up");
    let mut was_ready = false;
    let mut gen_seen = 0;
    let mut force = true;
    let mut ticks = 0u32;

    loop {
        if unsafe { dots_should_stop() } != 0 {
            break;
        }
        let mut ready = unsafe { dots_net_ready() } != 0;
        if !ready && ticks % 40 == 0 {
            let rc = unsafe { dots_net_connect() };
            if rc == 0 {
                log(b"relay connected");
                ready = true;
            } else {
                let last = unsafe { &mut *addr_of_mut!(CONNECT_ERR) };
                if *last != rc {
                    *last = rc;
                    log(b"relay connect failed");
                }
            }
        }
        if ready {
            unsafe { drain() };
        }
        let gen = unsafe { dots_net_gen() };
        if gen != gen_seen {
            gen_seen = gen;
            log(b"socket adopted");
            force = true;
            ticks = 0;
        }
        if ready && !was_ready {
            force = true;
            ticks = 0;
        }
        was_ready = ready;

        if ready {
            unsafe { send_frame(force) };
            if force {
                force = false;
                log(b"first paint sent");
            }
        }

        ticks += 1;
        if ticks >= REFRESH_TICKS {
            force = true;
            ticks = 0;
        }

        unsafe { dots_msleep(TICK_MS) };
    }

    log(b"core thread stop");
    0
}
