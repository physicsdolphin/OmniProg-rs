// SPDX-License-Identifier: GPL-3.0-or-later
//! Raw BOOT/IAP flasher for the XTW-5 (1a86:1001).
//!
//! This implements the vendor updater's raw USB flow:
//!   normal mode: 0xF0 (enter BOOT), optional 0x10 check
//!   BOOT mode:   0xF1 (1024-byte chunks), 0xF3 (length + MD5), 0xF2 (reboot)
//!
//! Usage:
//!   cargo run -p omniprog-transport --example xtw5_raw_flash -- <file.iap>
//!
//! The input file is padded with 0xFF to a 1024-byte boundary exactly as the
//! official XTW-5 updater does.

use nusb::transfer::{Bulk, In, Out};
use nusb::{Endpoint, Interface, MaybeFuture};
use std::time::{Duration, Instant};

const VID: u16 = 0x1A86;
const PID: u16 = 0x1001;
const EP_OUT: u8 = 0x02;
const EP_IN: u8 = 0x81;
const BOOT_SERIAL: &str = "102000001E";
const IO_TIMEOUT: Duration = Duration::from_secs(3);

type Res<T> = Result<T, String>;

fn crc16_modbus(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &byte in data {
        crc ^= u16::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xA001
            } else {
                crc >> 1
            };
        }
    }
    crc
}

fn encode_frame(cmd: u8, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(5 + payload.len());
    body.push(cmd);
    body.push(0);
    body.push(1);
    body.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    body.extend_from_slice(payload);
    let crc = crc16_modbus(&body);
    let mut frame = Vec::with_capacity(body.len() + 3);
    frame.push(0x02);
    frame.extend_from_slice(&body);
    frame.extend_from_slice(&crc.to_be_bytes());
    frame
}

fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut a0 = 0x67452301u32;
    let mut b0 = 0xefcdab89u32;
    let mut c0 = 0x98badcfeu32;
    let mut d0 = 0x10325476u32;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            *word = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

struct Frame {
    kind: u8,
    payload: Vec<u8>,
}

struct Handle {
    _interface: Interface,
    ep_out: Endpoint<Bulk, Out>,
    ep_in: Endpoint<Bulk, In>,
    serial: String,
}

fn open_info(info: nusb::DeviceInfo) -> Res<Handle> {
    let serial = info.serial_number().unwrap_or("").to_string();
    let product = info.product_string().unwrap_or("XTW-5").to_string();
    let device = info
        .open()
        .wait()
        .map_err(|e| format!("open {product} ({serial}): {e}"))?;
    let interface = device
        .claim_interface(0)
        .wait()
        .map_err(|e| format!("claim interface 0 ({serial}): {e}"))?;
    let ep_out = interface
        .endpoint::<Bulk, Out>(EP_OUT)
        .map_err(|e| format!("missing OUT endpoint 0x{EP_OUT:02x}: {e}"))?;
    let ep_in = interface
        .endpoint::<Bulk, In>(EP_IN)
        .map_err(|e| format!("missing IN endpoint 0x{EP_IN:02x}: {e}"))?;
    Ok(Handle {
        _interface: interface,
        ep_out,
        ep_in,
        serial,
    })
}

impl Handle {
    fn write_frame(&mut self, cmd: u8, payload: &[u8]) -> Res<()> {
        let frame = encode_frame(cmd, payload);
        let mut buf = self.ep_out.allocate(frame.len());
        buf.extend_from_slice(&frame);
        let completion = self.ep_out.transfer_blocking(buf, IO_TIMEOUT);
        match completion.status {
            Ok(()) if completion.actual_len == frame.len() => Ok(()),
            Ok(()) => Err(format!(
                "OUT short transfer: {} of {}",
                completion.actual_len,
                frame.len()
            )),
            Err(e) => Err(format!("OUT failed: {e:?}")),
        }
    }

    fn read_frame(&mut self, timeout: Duration) -> Res<Frame> {
        let mut bytes = Vec::new();
        loop {
            let mut buf = self.ep_in.allocate(512);
            buf.set_requested_len(512);
            let completion = self.ep_in.transfer_blocking(buf, timeout);
            match completion.status {
                Ok(()) => {
                    bytes.extend_from_slice(&completion.buffer[..completion.actual_len]);
                }
                Err(e) => return Err(format!("IN failed: {e:?}")),
            }
            if bytes.len() >= 8 {
                let len = (usize::from(bytes[4]) << 8) | usize::from(bytes[5]);
                let total = len + 8;
                if bytes.len() >= total {
                    if bytes[0] != 0x02 {
                        return Err(format!("bad response start 0x{:02X}", bytes[0]));
                    }
                    if total > bytes.len() || bytes[6 + len] != 0 {
                        return Err(format!("invalid response tail: {bytes:02X?}"));
                    }
                    return Ok(Frame {
                        kind: bytes[1],
                        payload: bytes[6..6 + len].to_vec(),
                    });
                }
            }
            if bytes.len() > 8192 {
                return Err("response too large".into());
            }
        }
    }

    fn command(&mut self, cmd: u8, payload: &[u8], timeout: Duration) -> Res<Frame> {
        self.write_frame(cmd, payload)?;
        self.read_frame(timeout)
    }

    /// The BOOT device sends its ACK only after processing each frame, so
    /// waiting for the response is sufficient; the vendor app's extra 1 s
    /// sleep is unnecessary.
    fn command_vendor(&mut self, cmd: u8, payload: &[u8], timeout: Duration) -> Res<Frame> {
        self.command(cmd, payload, timeout)
    }

    fn query_firmware(&mut self) -> Res<String> {
        let resp = self.command(0x10, &[], IO_TIMEOUT)?;
        let end = resp
            .payload
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(resp.payload.len());
        Ok(String::from_utf8_lossy(&resp.payload[..end])
            .trim()
            .to_string())
    }
}

fn xtw_devices() -> Res<Vec<nusb::DeviceInfo>> {
    let devices = nusb::list_devices()
        .wait()
        .map_err(|e| format!("list devices: {e}"))?;
    Ok(devices
        .into_iter()
        .filter(|d| d.vendor_id() == VID && d.product_id() == PID)
        .collect())
}

fn open_boot() -> Res<Handle> {
    for info in xtw_devices()? {
        if info.serial_number() == Some(BOOT_SERIAL) {
            let mut h = open_info(info)?;
            let fw = h.query_firmware().unwrap_or_default();
            if fw.starts_with("BOOT") {
                return Ok(h);
            }
            println!("device {BOOT_SERIAL} reported firmware {fw:?}, not BOOT");
        }
    }
    // Fallback: some BOOT builds may report another serial; probe every device.
    for info in xtw_devices()? {
        let serial = info.serial_number().unwrap_or_default().to_string();
        let mut h = match open_info(info) {
            Ok(h) => h,
            Err(e) => {
                println!("probe {serial}: {e}");
                continue;
            }
        };
        if let Ok(fw) = h.query_firmware()
            && fw.starts_with("BOOT")
        {
            return Ok(h);
        }
    }
    Err("XTW-5 BOOT device not found".into())
}

fn open_normal() -> Res<Handle> {
    for info in xtw_devices()? {
        if info.serial_number() == Some(BOOT_SERIAL) {
            continue;
        }
        if let Ok(h) = open_info(info) {
            return Ok(h);
        }
    }
    Err("XTW-5 normal-mode device not found".into())
}

fn trigger_boot() -> Res<()> {
    let mut h = open_normal()?;
    let fw = h.query_firmware()?;
    println!("normal device serial={} firmware={fw}", h.serial);
    if fw.starts_with("BOOT") {
        println!("device is already in BOOT mode");
        return Ok(());
    }
    let resp = h.command(0xF0, &[], IO_TIMEOUT)?;
    println!(
        "0xF0 response kind=0x{:02X} payload={:02X?}",
        resp.kind, resp.payload
    );
    // Let the firmware write its boot flag and reset before releasing the handle.
    std::thread::sleep(Duration::from_millis(300));
    drop(h);
    Ok(())
}

fn wait_for_boot() -> Res<Handle> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match open_boot() {
            Ok(h) => return Ok(h),
            Err(e) => {
                if Instant::now() >= deadline {
                    return Err(format!("timed out waiting for BOOT mode: {e}"));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn wait_for_normal() -> Res<Handle> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(mut h) = open_normal()
            && let Ok(fw) = h.query_firmware()
            && !fw.starts_with("BOOT")
        {
            println!("normal device back: serial={} firmware={fw}", h.serial);
            return Ok(h);
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for normal firmware after 0xF2".into());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn reboot_boot_mode() -> Res<()> {
    let mut boot = open_boot()?;
    let fw = boot.query_firmware()?;
    println!("BOOT firmware={fw} serial={}", boot.serial);
    boot.write_frame(0xF2, &[])?;
    println!("0xF2 reboot sent; keeping interface open for reset");
    match boot.read_frame(Duration::from_secs(1)) {
        Ok(resp) => println!(
            "0xF2 response kind=0x{:02X} payload={:02X?}",
            resp.kind, resp.payload
        ),
        Err(e) => println!("0xF2 response read: {e}"),
    }
    std::thread::sleep(Duration::from_millis(200));
    drop(boot);
    match wait_for_normal() {
        Ok(_) => Ok(()),
        Err(e) => {
            for info in xtw_devices()? {
                println!(
                    "still present: serial={:?} product={:?}",
                    info.serial_number(),
                    info.product_string()
                );
            }
            Err(e)
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 2 && args[1] == "--reboot" {
        if let Err(err) = reboot_boot_mode() {
            eprintln!("ERROR: {err}");
            std::process::exit(1);
        }
        return;
    }
    if args.len() == 3 && args[1] == "--check" {
        match load_iap_payload(&args[2]) {
            Ok((meta, data)) => {
                let digest = md5(&data);
                println!(
                    "container={} iap.bin@{:#x} len={:#x} padded={:#x} chunks={} md5={}",
                    meta.container_len,
                    meta.entry_offset,
                    meta.entry_len,
                    data.len(),
                    data.len() / 1024,
                    digest
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>()
                );
            }
            Err(e) => {
                eprintln!("ERROR: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if args.len() != 2 {
        eprintln!("usage: xtw5_raw_flash [--check] <file.iap>");
        std::process::exit(2);
    }
    if let Err(err) = run(&args[1]) {
        eprintln!("ERROR: {err}");
        std::process::exit(1);
    }
}

struct IapMeta {
    container_len: usize,
    entry_offset: usize,
    entry_len: usize,
}

/// The official updater parses the `.iap` container, extracts the `iap.bin`
/// entry (offset/length from the 32-byte directory entry), and sends only
/// that raw app image to the bootloader. The bootloader writes it directly
/// to the application flash base; the container header and `ver.bin` are
/// never sent.
fn load_iap_payload(path: &str) -> Res<(IapMeta, Vec<u8>)> {
    let container = std::fs::read(path).map_err(|e| format!("read {path}: {e}"))?;
    if container.len() < 0x80 || container[0] != 0x03 || container[1] != 0x69 {
        return Err(format!("{path}: not an XTW-5 IAP container"));
    }
    let entries = container[6] as usize;
    let max_header = (container[7] as usize) << 11;
    for i in 0..entries {
        let off = 0x80 + i * 32;
        if off + 32 > container.len() || off >= max_header {
            break;
        }
        let name_bytes = &container[off..off + 16];
        let name_len = name_bytes
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(name_bytes.len());
        if &name_bytes[..name_len] != b"iap.bin" {
            continue;
        }
        let entry_offset = (usize::from(container[off + 26]) << 16)
            | (usize::from(container[off + 27]) << 8)
            | usize::from(container[off + 28]);
        let entry_len = (usize::from(container[off + 29]) << 16)
            | (usize::from(container[off + 30]) << 8)
            | usize::from(container[off + 31]);
        if entry_len == 0 || entry_offset + entry_len > container.len() {
            return Err(format!(
                "{path}: iap.bin range {entry_offset:#x}+{entry_len:#x} exceeds container {}",
                container.len()
            ));
        }
        let mut data = container[entry_offset..entry_offset + entry_len].to_vec();
        while data.len() % 1024 != 0 {
            data.push(0xFF);
        }
        return Ok((
            IapMeta {
                container_len: container.len(),
                entry_offset,
                entry_len,
            },
            data,
        ));
    }
    Err(format!("{path}: iap.bin entry not found"))
}

fn run(path: &str) -> Res<()> {
    let (meta, mut data) = load_iap_payload(path)?;
    while data.len() % 1024 != 0 {
        data.push(0xFF);
    }
    let digest = md5(&data);
    println!(
        "file={path} container={} iap.bin@{:#x} len={:#x} padded={:#x} ({} chunks) md5={}",
        meta.container_len,
        meta.entry_offset,
        meta.entry_len,
        data.len(),
        data.len() / 1024,
        digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );

    // If already in BOOT mode (e.g. after a failed/interrupted update), use it directly.
    let mut boot = match open_boot() {
        Ok(h) => {
            println!("device already in BOOT mode (serial={})", h.serial);
            h
        }
        Err(_) => {
            trigger_boot()?;
            wait_for_boot()?
        }
    };
    let fw = boot.query_firmware()?;
    println!("BOOT firmware={fw} serial={}", boot.serial);
    if !fw.starts_with("BOOT") {
        return Err(format!("unexpected BOOT firmware response {fw:?}"));
    }

    let mut offset = 0usize;
    let mut chunks = 0usize;
    let total_chunks = data.len() / 1024;
    while offset < data.len() {
        let mut payload = Vec::with_capacity(1030);
        payload.extend_from_slice(&(offset as u32).to_be_bytes());
        payload.extend_from_slice(&0x0400u16.to_be_bytes());
        payload.extend_from_slice(&data[offset..offset + 1024]);

        let mut last_err = String::new();
        let mut ok = false;
        for attempt in 1..=8 {
            match boot.command_vendor(0xF1, &payload, IO_TIMEOUT) {
                Ok(resp) => {
                    // The official updater only checks that the frame itself is
                    // valid for 0xF1 (unlike 0xF3, where kind 0 means verified).
                    if chunks == 0 && offset == 0 {
                        println!(
                            "0xF1 first ACK kind=0x{:02X} payload={:02X?}",
                            resp.kind, resp.payload
                        );
                    }
                    ok = true;
                    break;
                }
                Err(e) => last_err = e,
            }
            println!("chunk {chunks}/{total_chunks} attempt {attempt} failed: {last_err}");
            std::thread::sleep(Duration::from_millis(100));
        }
        if !ok {
            return Err(format!("write failed at offset 0x{offset:X}: {last_err}"));
        }
        offset += 1024;
        chunks += 1;
        if chunks.is_multiple_of(8) || chunks == total_chunks {
            println!("written {chunks}/{total_chunks} chunks (0x{offset:X} bytes)");
        }
    }

    let mut verify = Vec::with_capacity(20);
    verify.extend_from_slice(&(data.len() as u32).to_be_bytes());
    verify.extend_from_slice(&digest);
    let resp = boot.command_vendor(0xF3, &verify, Duration::from_secs(15))?;
    println!(
        "0xF3 verify response kind=0x{:02X} payload={:02X?}",
        resp.kind, resp.payload
    );
    if resp.kind != 0 {
        return Err("BOOT firmware rejected image verification (0xF3)".into());
    }

    boot.write_frame(0xF2, &[])?;
    println!("0xF2 reboot sent; waiting for reset");
    match boot.read_frame(Duration::from_secs(1)) {
        Ok(resp) => println!(
            "0xF2 response kind=0x{:02X} payload={:02X?}",
            resp.kind, resp.payload
        ),
        Err(e) => println!("0xF2 response read: {e}"),
    }
    std::thread::sleep(Duration::from_millis(200));
    drop(boot);

    let mut normal = wait_for_normal()?;
    let speed = normal.command(0x3A, &[1], IO_TIMEOUT);
    match speed {
        Ok(resp) => println!(
            "0x3A 18MHz response kind=0x{:02X} payload={:02X?}",
            resp.kind, resp.payload
        ),
        Err(e) => println!("0x3A probe failed: {e}"),
    }
    Ok(())
}
