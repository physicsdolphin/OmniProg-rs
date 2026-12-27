// SPDX-License-Identifier: GPL-3.0-or-later
use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use omniprog_core::image::ImageLayout;
use omniprog_core::plan::PlanMode;
use omniprog_core::{
    BufferVerifyStatus, ByteRange, ChipDatabase, ChipFamily, ChipSpec, DifferentialMode,
    DualBuffer, MemoryPattern, OperationOptions, OperationReport, ProgrammerSession, Progress,
    SocketMode, SpiChannelSetting, SpiSpeed, SpiVcc, WriteMode, crc32, spi_channel_label,
};
use omniprog_testkit::MockProgrammer;
use omniprog_testkit::samples::{i2c_chip, microwire_chip, spi_nand_chip, spi_nor_chip};
use omniprog_transport::DriverBackend;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn parse_num(s: &str) -> std::result::Result<u64, String> {
    let s = s.trim().replace('_', "");
    let lower = s.to_ascii_lowercase();
    let (number, multiplier) = if let Some(n) = lower
        .strip_suffix("kib")
        .or_else(|| lower.strip_suffix('k'))
    {
        (n, 1024u64)
    } else if let Some(n) = lower
        .strip_suffix("mib")
        .or_else(|| lower.strip_suffix('m'))
    {
        (n, 1024 * 1024)
    } else if let Some(n) = lower.strip_suffix('g') {
        (n, 1024 * 1024 * 1024)
    } else {
        (lower.as_str(), 1)
    };
    let value = if let Some(hex) = number.strip_prefix("0x") {
        u64::from_str_radix(hex, 16)
    } else {
        number.parse::<u64>()
    }
    .map_err(|_| format!("invalid number: {s}"))?;
    value
        .checked_mul(multiplier)
        .ok_or_else(|| format!("number overflows u64: {s}"))
}

#[derive(Parser)]
#[command(
    name = "omniprog",
    version,
    about = "OmniProg-rs command line programmer (CH341A, XTW-5, XTW100, Minpro-I, EZP2025, CH347, XTW-3 and mock)"
)]
struct Cli {
    /// Use an in-memory chip simulator instead of programmer hardware.
    #[arg(long, global = true)]
    mock: bool,
    /// With --mock: start from an erased chip instead of a deterministic pattern.
    #[arg(long, global = true)]
    erased: bool,
    /// Programmer board profile (for example ch341a_3v3 for CH341A).
    #[arg(long, global = true, default_value = "ch341a_3v3")]
    profile: String,
    /// Programmer backend: winusb (CH341A direct USB), libusb/wch (Windows CH341A drivers), xtw5 (XTW-5 direct USB), xtw100 (XTW100 libusb-win32, Windows), minproi (Minpro-I libusb-win32, Windows), ezp2025 (EZP2025 HID, Windows), ch347 (CH347 WCH driver, Windows) or xtw3 (XTW-3 USB mass-storage mode, Windows).
    #[arg(long, global = true, value_enum, default_value = "winusb")]
    driver: DriverArg,
    /// Zero-based USB device index for the selected backend.
    #[arg(long, global = true)]
    device: Option<usize>,
    /// XTW-5/XTW100/CH347 SPI clock (for example 60, 36, 18, 9, 4.5, 2.25 or 1.125 MHz, or 562.5/281.25 kHz).
    /// XTW100 and CH347 accept all eight steps of their own series; XTW-5 offers 18 MHz down to 1.125 MHz, and its two kHz steps need firmware whose 0x3A handler accepts speed codes 6 and 7.
    #[arg(long, global = true)]
    spi_speed: Option<String>,
    /// EZP2025 vendor programming speed index (0..7) or label (12MHz, 6MHz, 3MHz, 1.5MHz, 750KHz, 375KHz, 185KHz, 95KHz).
    #[arg(long, global = true)]
    ezp_speed: Option<String>,
    /// XTW-5 SPI channel: auto, 0 (SPI1), 1 (SPI2), or SPI1/SPI2.
    #[arg(long, global = true)]
    channel: Option<String>,
    /// XTW-5 SPI VCC override via 0x39: auto, 1.8 or 3.3.
    #[arg(long, global = true)]
    vcc: Option<String>,
    /// XTW-3 socket mode: normal (CH1) or dual (CH1&CH2).
    #[arg(long, global = true)]
    xtw3_mode: Option<String>,
    /// Chip selector: database index, exact model name, or mock alias (nor, i2c, microwire, nand).
    #[arg(long, global = true)]
    chip: Option<String>,
    /// Alternative IMSProg.Dat database file.
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum DriverArg {
    #[value(name = "winusb")]
    WinUsb,
    #[value(name = "libusb")]
    Libusb,
    #[value(name = "wch")]
    Wch,
    #[value(name = "xtw5")]
    Xtw5,
    #[value(name = "xtw100")]
    Xtw100,
    #[value(name = "minproi")]
    MinproI,
    #[value(name = "ezp2025")]
    Ezp2025,
    #[value(name = "ch347")]
    Ch347,
    #[value(name = "xtw3")]
    Xtw3,
}

impl From<DriverArg> for DriverBackend {
    fn from(value: DriverArg) -> Self {
        match value {
            DriverArg::WinUsb => DriverBackend::WinUsb,
            DriverArg::Libusb => DriverBackend::Libusb,
            DriverArg::Wch => DriverBackend::Wch,
            DriverArg::Xtw5 => DriverBackend::Xtw5,
            DriverArg::Xtw100 => DriverBackend::Xtw100,
            DriverArg::MinproI => DriverBackend::MinproI,
            DriverArg::Ezp2025 => DriverBackend::Ezp2025,
            DriverArg::Ch347 => DriverBackend::Ch347,
            DriverArg::Xtw3 => DriverBackend::Xtw3,
        }
    }
}

#[derive(Subcommand, Clone)]
enum Command {
    /// List connected programmer devices for the selected backend.
    Devices,
    /// Open the programmer and print its info (for Minpro-I this includes
    /// hardware/firmware/serial from command 0x0C).
    Info,
    /// Search the chip database.
    Chips {
        query: Option<String>,
        #[arg(long)]
        family: Option<String>,
        #[arg(long, default_value_t = 40)]
        limit: usize,
    },
    /// Identify a chip using JEDEC / NAND ID.
    Detect {
        #[arg(long, default_value = "nor")]
        kind: String,
    },
    /// Read the selected chip's raw ID via the programmer read-ID command
    /// (EZP2025 command 0x01, three bytes; the chip must be selected).
    ReadId,
    /// Query per-channel chip presence (XTW-3/XTW-5 command 0x38) and print the state.
    Sockets,
    /// Read a range into a BIN or Intel HEX file.
    Read {
        #[arg(long)]
        out: PathBuf,
        #[arg(long, value_parser = parse_num, default_value = "0")]
        offset: u64,
        #[arg(long, value_parser = parse_num)]
        length: Option<u64>,
        #[arg(long)]
        ihex: bool,
        /// Save NAND spare/OOB data read along with the main area.
        #[arg(long)]
        spare_out: Option<PathBuf>,
    },
    /// Write a BIN or Intel HEX file (only the file's ranges are touched).
    /// Differential write is enabled by default; pass --full to write every
    /// target byte.
    Write {
        #[arg(long)]
        input: PathBuf,
        /// Offset for BIN input; Intel HEX uses its own addresses.
        #[arg(long, value_parser = parse_num, default_value = "0")]
        offset: u64,
        #[arg(long)]
        no_verify: bool,
        /// Force legacy USB full-read verification even when the programmer
        /// supports firmware-internal CRC32 fast verify.
        #[arg(long)]
        slow_verify: bool,
        /// Disable the default differential write and write every target byte.
        #[arg(long)]
        full: bool,
        /// Accepted for compatibility; differential write is now the default.
        #[arg(long, hide = true)]
        differential: bool,
        /// Skip all-0xFF pages judged from the write buffer (跳空) and program
        /// the remaining pages directly without read-modify-write. The chip is
        /// assumed already blank where pages are skipped; no automatic blank
        /// check is performed. When combined with differential write (default),
        /// skip-blank still runs directly and only emits a log reminder.
        #[arg(long)]
        skip_blank: bool,
        /// Save a per-block backup here before modifying the chip.
        #[arg(long)]
        backup_dir: Option<PathBuf>,
        /// Patch a 32-bit serial number into the write buffer before programming
        /// (decimal or 0x-prefixed; stored 4 bytes little-endian).
        #[arg(long)]
        serial_number: Option<String>,
        /// Byte offset for --serial-number (default 0, matching vendor START=0).
        #[arg(long, value_parser = parse_num, default_value = "0")]
        serial_offset: u64,
    },
    /// Production copy the full chip between XTW-5 SPI channels with a
    /// differential RMW write and post-copy verification.
    Copy {
        /// Source channel: 0 (SPI1) or 1 (SPI2).
        #[arg(long, default_value_t = 0)]
        from: u8,
        /// Destination channel: 0 (SPI1) or 1 (SPI2).
        #[arg(long, default_value_t = 1)]
        to: u8,
        /// Source chip selector (database name/id). Defaults to global --chip.
        #[arg(long)]
        from_chip: Option<String>,
        /// Destination chip selector (database name/id). Defaults to the source chip.
        #[arg(long)]
        to_chip: Option<String>,
        /// Skip post-copy verification of the destination against the source.
        #[arg(long)]
        no_verify: bool,
    },
    /// Erase affected hardware erase units (no pre-read/verify by default).
    Erase {
        #[arg(long, value_parser = parse_num, default_value = "0")]
        offset: u64,
        #[arg(long, value_parser = parse_num)]
        length: Option<u64>,
        /// Restore data outside the range within affected erase units.
        #[arg(long)]
        preserve_outside: bool,
        #[arg(long)]
        backup_dir: Option<PathBuf>,
    },
    /// Read the chip and compare a BIN or Intel HEX file with it. Uses
    /// firmware-internal CRC32 fast verify when available.
    Verify {
        #[arg(long)]
        input: PathBuf,
        #[arg(long, value_parser = parse_num, default_value = "0")]
        offset: u64,
        /// Force legacy USB full-read verification even when the programmer
        /// supports firmware-internal CRC32 fast verify.
        #[arg(long)]
        slow_verify: bool,
    },
    /// Check that a range is erased (all 0xFF), using firmware-internal direct
    /// scan on XTW-5 `.8K/.8P` (returns the first non-0xFF address on failure).
    /// Pass --pattern to check a repeated byte or little-endian DWORD instead.
    BlankCheck {
        #[arg(long, value_parser = parse_num, default_value = "0")]
        offset: u64,
        #[arg(long, value_parser = parse_num)]
        length: Option<u64>,
        /// Expected value in hex: 1-2 digits checks every byte (e.g. AA); 3-8
        /// digits checks every little-endian 32-bit word (e.g. 12345678).
        #[arg(long)]
        pattern: Option<String>,
    },
    /// Read and display SFDP parameters (SPI NOR).
    Sfdp,
    /// Print a read-only plan estimate for a write or erase.
    Preview {
        #[arg(long, value_enum)]
        mode: PreviewMode,
        #[arg(long, value_parser = parse_num, default_value = "0")]
        offset: u64,
        #[arg(long, value_parser = parse_num)]
        length: Option<u64>,
        #[arg(long)]
        no_preserve: bool,
    },
    /// Read a range and report effective throughput and USB statistics.
    Bench {
        #[arg(long, value_parser = parse_num)]
        size: Option<u64>,
        #[arg(long, value_parser = parse_num, default_value = "0")]
        offset: u64,
    },
    /// Train the target SPI clock / programming speed (XTW-5 / XTW100 / CH347 /
    /// EZP2025) on a 4 KiB non-FF reference segment and select the highest
    /// stable rate for the current wiring/adapter.
    SpiTrain,
    /// Compute CRC-32 (IEEE) of a raw file, or read a chip range and hash it.
    Crc32 {
        /// File whose raw bytes are hashed; omit to read from the chip (--chip).
        #[arg(long)]
        input: Option<PathBuf>,
        #[arg(long, value_parser = parse_num, default_value = "0")]
        offset: u64,
        #[arg(long, value_parser = parse_num)]
        length: Option<u64>,
    },
    /// Read-only diagnostics. Never reads, erases or programs a target chip.
    Diag {
        #[command(subcommand)]
        action: DiagAction,
    },
    /// Read, program, or erase an SPI NOR security register.
    Security {
        #[command(subcommand)]
        action: SecurityAction,
    },
    /// Read/write EZP2025 fuse and lock bytes (commands 0x03/0x04/0x06; max 43 bytes).
    Fuse {
        #[command(subcommand)]
        action: FuseAction,
    },
    /// Read bytes from the XTW-3 onboard (offline-project) storage image.
    Xtw3OnboardRead {
        #[arg(long)]
        out: PathBuf,
        #[arg(long, value_parser = parse_num)]
        length: u64,
    },
    /// Write an image to the XTW-3 onboard (offline-project) storage.
    Xtw3OnboardWrite {
        #[arg(long)]
        input: PathBuf,
    },
    /// Read back and compare the XTW-3 onboard storage image with a file.
    Xtw3OnboardVerify {
        #[arg(long)]
        input: PathBuf,
    },
    /// Upload an offline-project configuration blob (max 512 bytes) via XTW-3 command 0x44.
    Xtw3ConfigUpload {
        #[arg(long)]
        input: PathBuf,
    },
}

#[derive(Subcommand, Clone)]
enum DiagAction {
    /// Enumerate known USB programmers, usbfs node permissions and kernel
    /// driver bindings. Does not open the USB device.
    Usb,
    /// Open interface 0 of the selected XTW-5/XTW-5F, verify the endpoints and
    /// query firmware, model and serial strings. Sends no chip, channel,
    /// speed, voltage or BOOT command.
    ProbeXtw5,
}

#[derive(Subcommand, Clone)]
enum SecurityAction {
    /// Read a security register and optionally save its bytes.
    Read {
        /// 1-based security register number (matching the App tabs).
        #[arg(long, default_value_t = 1)]
        register: usize,
        /// Optional file to write the register bytes to.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Program a security register from a binary file of exactly its size.
    Write {
        /// 1-based security register number (matching the App tabs).
        #[arg(long, default_value_t = 1)]
        register: usize,
        /// Binary file containing one full register's bytes.
        #[arg(long)]
        input: PathBuf,
    },
    /// Erase a security register (only profiles with an erase opcode).
    Erase {
        /// 1-based security register number (matching the App tabs).
        #[arg(long, default_value_t = 1)]
        register: usize,
    },
}

#[derive(Subcommand, Clone)]
enum FuseAction {
    /// Read fuse bytes (command 0x03); length 1 also reads a lock byte.
    Read {
        #[arg(long, default_value_t = 1)]
        length: u8,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Write fuse bytes (command 0x04).
    Write {
        #[arg(long, conflicts_with = "input")]
        data: Option<String>,
        #[arg(long, conflicts_with = "data")]
        input: Option<PathBuf>,
    },
    /// Read one lock byte (command 0x03 with length 1).
    LockRead {
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Write lock bytes (command 0x06).
    #[command(alias = "lock")]
    LockWrite {
        #[arg(long, conflicts_with = "input")]
        data: Option<String>,
        #[arg(long, conflicts_with = "data")]
        input: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum PreviewMode {
    Write,
    Erase,
}

fn load_db(cli: &Cli) -> Result<ChipDatabase> {
    match &cli.db {
        Some(path) => {
            ChipDatabase::load_file(path).with_context(|| format!("load {}", path.display()))
        }
        None => ChipDatabase::bundled().context("load bundled chip database"),
    }
}

fn mock_sample(kind: &str) -> Result<ChipSpec> {
    match kind.to_ascii_lowercase().as_str() {
        "nor" | "spi-nor" | "mocknor" => Ok(spi_nor_chip(1024 * 1024, 4096, false)),
        "nor4" => Ok(spi_nor_chip(1024 * 1024, 4096, true)),
        "i2c" | "24xx" | "mocki2c" => Ok(i2c_chip(64 * 1024, 64)),
        "microwire" | "93xx" | "mock93" => Ok(microwire_chip(2048, 16, 10)),
        "nand" | "spi-nand" | "mocknand" => Ok(spi_nand_chip(16, 64)),
        other => bail!("unknown mock chip alias '{other}' (use nor, i2c, microwire, nand)"),
    }
}

fn select_chip_selector(selector: &str, db: &ChipDatabase, mock: bool) -> Result<ChipSpec> {
    if mock && let Ok(chip) = mock_sample(selector) {
        return Ok(chip);
    }
    if let Ok(index) = selector.parse::<usize>()
        && let Some(chip) = db.get(index)
    {
        return Ok(chip.clone());
    }
    let exact: Vec<&ChipSpec> = db
        .chips()
        .iter()
        .filter(|c| {
            c.name.eq_ignore_ascii_case(selector) || c.display_name().eq_ignore_ascii_case(selector)
        })
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0].clone());
    }
    let matches = db.search(selector, None);
    if matches.len() == 1 {
        return Ok(matches[0].clone());
    }
    if matches.is_empty() {
        bail!("no chip matches '{selector}' (try `omniprog chips {selector}`)");
    }
    eprintln!("Multiple chips match '{selector}'; use an exact name or database index:");
    for chip in matches.iter().take(12) {
        eprintln!(
            "  [{}] {:<12} {:<10} {:<5} {}",
            chip.id,
            chip.name,
            chip.family.label(),
            chip.voltage.label(),
            chip.display_name()
        );
    }
    bail!("ambiguous chip selector '{selector}'")
}

fn select_chip(cli: &Cli, db: &ChipDatabase) -> Result<ChipSpec> {
    let selector = cli.chip.as_deref().ok_or_else(|| {
        anyhow!("--chip is required (database name/id, or a mock alias with --mock)")
    })?;
    select_chip_selector(selector, db, cli.mock)
}

fn parse_pattern(raw: &str) -> Result<MemoryPattern> {
    let trimmed = raw.trim();
    let digits = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("invalid --pattern '{raw}': expected 1-2 hex digits for a byte or 3-8 for a DWORD");
    }
    if digits.len() <= 2 {
        let value =
            u8::from_str_radix(digits, 16).map_err(|_| anyhow!("invalid byte pattern '{raw}'"))?;
        Ok(MemoryPattern::Byte(value))
    } else if digits.len() <= 8 {
        let value = u32::from_str_radix(digits, 16)
            .map_err(|_| anyhow!("invalid DWORD pattern '{raw}'"))?;
        Ok(MemoryPattern::Dword(value))
    } else {
        bail!("invalid --pattern '{raw}': pattern has more than 8 hex digits");
    }
}

/// Parse an XTW-5 / XTW100 / CH347 SPI clock. A bare number is MHz; `mhz`/`m`,
/// `khz`/`k` and `hz` suffixes are accepted case-insensitively, so `1.125`,
/// `1.125mhz`, `562.5k`, `281.25 kHz`, `60` and `468.75` all resolve. The
/// value must equal one of the XTW100 or CH347 clock steps exactly (XTW-5
/// offers the subset in [`SpiSpeed::ALL`]).
fn parse_spi_speed(raw: &str) -> Result<SpiSpeed> {
    let text = raw
        .trim()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    let (number, unit) = if let Some(rest) = text.strip_suffix("mhz").or(text.strip_suffix('m')) {
        (rest, Some(1_000_000.0))
    } else if let Some(rest) = text.strip_suffix("khz").or(text.strip_suffix('k')) {
        (rest, Some(1_000.0))
    } else if let Some(rest) = text.strip_suffix("hz") {
        (rest, Some(1.0))
    } else {
        (text.as_str(), None)
    };
    let value = number.parse::<f64>().ok().filter(|value| value.is_finite());
    // Bare numbers are MHz, falling back to kHz so `562.5`, `281.25` and
    // `468.75` name the slow steps directly.
    let units: &[f64] = match unit {
        Some(unit) => &[unit],
        None => &[1_000_000.0, 1_000.0],
    };
    let speed = value.and_then(|value| {
        units.iter().find_map(|unit| {
            let hz = value * unit;
            SpiSpeed::XTW100_STEPS
                .into_iter()
                .chain(SpiSpeed::CH347_STEPS)
                .find(|speed| f64::from(speed.hz()) == hz)
        })
    });
    speed.ok_or_else(|| {
        anyhow!(
            "invalid --spi-speed '{raw}' (XTW100: 36, 18, 9, 4.5, 2.25, 1.125 MHz, \
             562.5 or 281.25 kHz; CH347: 60, 30, 15, 7.5, 3.75, 1.875 MHz, 937.5 or 468.75 kHz; \
             XTW-5: 18 MHz down to 281.25 kHz, e.g. 562.5k)"
        )
    })
}

fn parse_channel(raw: &str) -> Result<SpiChannelSetting> {
    let normalized = raw.trim().to_ascii_lowercase().replace(['_', '-'], "");
    match normalized.as_str() {
        "auto" | "" => Ok(SpiChannelSetting::Auto),
        "0" | "ch0" | "channel0" | "spi1" => Ok(SpiChannelSetting::Fixed(0)),
        "1" | "ch1" | "channel1" | "spi2" => Ok(SpiChannelSetting::Fixed(1)),
        _ => bail!("invalid --channel '{raw}' (use auto, 0/SPI1 or 1/SPI2)"),
    }
}

fn apply_cli_channel(cli: &Cli, session: &mut ProgrammerSession) -> Result<()> {
    let Some(raw) = cli.channel.as_deref() else {
        return Ok(());
    };
    let setting = parse_channel(raw)?;
    if !session.supports_spi_channel_selection() {
        if matches!(setting, SpiChannelSetting::Auto) {
            return Ok(());
        }
        bail!("--channel is only supported by the XTW-5 backend");
    }
    session
        .set_spi_channel(setting)
        .with_context(|| format!("set XTW-5 SPI channel '{}'", setting.label()))?;
    if let Some(state) = session.spi_channel_state() {
        println!(
            "XTW-5 SPI channel set to {} (active channel {}, detected channels: 0={}, 1={})",
            setting.label(),
            state.active,
            if state.available[0] { "yes" } else { "no" },
            if state.available[1] { "yes" } else { "no" }
        );
        if !state.boost_capable {
            println!(
                "note: channel 1 (SPI2) is fixed at 18 MHz; read/write boost is only available on channel 0 (SPI1)"
            );
        }
    }
    Ok(())
}

fn parse_vcc(raw: &str) -> Result<Option<SpiVcc>> {
    let normalized = raw.trim().to_ascii_lowercase().replace([' ', 'v'], "");
    match normalized.trim() {
        "auto" | "" => Ok(None),
        "1.8" => Ok(Some(SpiVcc::V1_8)),
        "3.3" => Ok(Some(SpiVcc::V3_3)),
        _ => bail!("invalid --vcc '{raw}' (use auto, 1.8 or 3.3)"),
    }
}

fn apply_cli_vcc(
    cli: &Cli,
    session: &mut ProgrammerSession,
    chip: Option<&ChipSpec>,
) -> Result<()> {
    let Some(raw) = cli.vcc.as_deref() else {
        return Ok(());
    };
    let vcc = parse_vcc(raw)?;
    if !session.supports_vcc_override() {
        if vcc.is_none() {
            return Ok(());
        }
        bail!("--vcc is only supported by the XTW-5 backend");
    }
    session
        .set_vcc_override(chip, vcc)
        .with_context(|| format!("set XTW-5 SPI VCC override '{raw}'"))?;
    match vcc {
        Some(value) => println!("XTW-5 SPI VCC override set to {}", value.label()),
        None => println!("XTW-5 SPI VCC override set to auto"),
    }
    Ok(())
}

fn apply_cli_spi_speed(cli: &Cli, session: &mut ProgrammerSession) -> Result<()> {
    let Some(raw) = cli.spi_speed.as_deref() else {
        return Ok(());
    };
    let speed = parse_spi_speed(raw)?;
    if !session.supports_spi_speed() {
        bail!("--spi-speed is only supported by the XTW-5, XTW100 and CH347 backends");
    }
    let label = match session.info().id.as_str() {
        "xtw100" => "XTW100",
        "minproi" => "Minpro-I",
        "ch347" => "CH347",
        _ => "XTW-5",
    };
    if !session.programmer_mut().spi_speed_steps().contains(&speed) {
        if label == "XTW100" {
            bail!(
                "--spi-speed {}: XTW100 takes 36, 18, 9, 4.5, 2.25, 1.125 MHz or 562.5/281.25 kHz",
                speed.label()
            );
        }
        if label == "CH347" {
            bail!(
                "--spi-speed {}: CH347 takes 60, 30, 15, 7.5, 3.75, 1.875 MHz or 937.5/468.75 kHz",
                speed.label()
            );
        }
        bail!(
            "--spi-speed {}: the connected XTW-5 firmware does not take 0x3A speed codes 6/7 \
             (stock and .8B-.8N builds accept 1..5 only; .8L accepts 1..7); \
             use 18, 9, 4.5, 2.25 or 1.125 MHz, or flash the .8L build for 562.5/281.25 kHz",
            speed.label()
        );
    }
    session
        .set_spi_speed(speed)
        .with_context(|| format!("set SPI speed {}", speed.label()))?;
    println!("{} SPI speed set to {}", label, speed.label());
    Ok(())
}

fn parse_xtw3_mode(raw: &str) -> Result<SocketMode> {
    let normalized = raw.trim().to_ascii_lowercase().replace(['_', '-', ' '], "");
    match normalized.as_str() {
        "normal" | "ch1" | "0" | "普通" | "普通模式" => Ok(SocketMode::Normal),
        "dual" | "both" | "ch1ch2" | "2" | "一拖二" | "一拖二模式" => Ok(SocketMode::Dual),
        _ => bail!("invalid --xtw3-mode '{raw}' (use normal or dual; 普通模式/一拖二模式)"),
    }
}

fn apply_cli_xtw3_mode(cli: &Cli, session: &mut ProgrammerSession) -> Result<()> {
    let Some(raw) = cli.xtw3_mode.as_deref() else {
        return Ok(());
    };
    let mode = parse_xtw3_mode(raw)?;
    if !session.supports_socket_mode() {
        bail!("--xtw3-mode is only supported by the XTW-3 backend");
    }
    session
        .set_socket_mode(mode)
        .with_context(|| format!("set XTW-3 socket mode {}", mode.label()))?;
    println!("XTW-3 socket mode set to {}", mode.label());
    Ok(())
}

fn parse_speed_index(raw: &str) -> Result<u8> {
    let normalized = raw.trim().to_ascii_lowercase().replace([' ', '_', '-'], "");
    const LABELS: [&str; 8] = [
        "12mhz", "6mhz", "3mhz", "1.5mhz", "750khz", "375khz", "185khz", "95khz",
    ];
    if let Some(index) = LABELS.iter().position(|label| *label == normalized) {
        return Ok(index as u8);
    }
    if let Ok(index) = normalized.parse::<u8>()
        && index < 8
    {
        return Ok(index);
    }
    bail!(
        "invalid --ezp-speed '{raw}' (use index 0..7 or one of 12MHz, 6MHz, 3MHz, 1.5MHz, 750KHz, 375KHz, 185KHz, 95KHz)"
    )
}

fn apply_cli_speed_index(cli: &Cli, session: &mut ProgrammerSession) -> Result<()> {
    let Some(raw) = cli.ezp_speed.as_deref() else {
        return Ok(());
    };
    if !session.supports_speed_index() {
        bail!("--ezp-speed is only supported by the EZP2025 backend");
    }
    let index = parse_speed_index(raw)?;
    let label = session
        .speed_index_labels()
        .get(index as usize)
        .copied()
        .unwrap_or("?");
    session
        .set_speed_index(index)
        .with_context(|| format!("set EZP2025 programming speed '{raw}'"))?;
    println!("EZP2025 programming speed set to {label} (index {index})");
    Ok(())
}

fn parse_hex_bytes(raw: &str) -> Result<Vec<u8>> {
    let cleaned: String = raw
        .trim()
        .replace("0x", "")
        .replace("0X", "")
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != ',' && *ch != '_')
        .collect();
    if cleaned.is_empty() || !cleaned.len().is_multiple_of(2) {
        bail!("hex byte data must contain an even number of hex digits");
    }
    if !cleaned.chars().all(|ch| ch.is_ascii_hexdigit()) {
        bail!("hex byte data contains non-hex characters");
    }
    let mut out = Vec::with_capacity(cleaned.len() / 2);
    for chunk in cleaned.as_bytes().chunks(2) {
        let text = std::str::from_utf8(chunk).map_err(|_| anyhow!("hex byte data is not ASCII"))?;
        out.push(u8::from_str_radix(text, 16).map_err(|_| anyhow!("invalid hex byte '{text}'"))?);
    }
    Ok(out)
}

fn resolve_fuse_data(data: Option<String>, input: Option<PathBuf>) -> Result<Vec<u8>> {
    match (data, input) {
        (Some(text), None) => parse_hex_bytes(&text),
        (None, Some(path)) => fs::read(&path).with_context(|| format!("read {}", path.display())),
        _ => bail!("specify exactly one of --data <HEX> or --input <FILE>"),
    }
}

fn open_session(cli: &Cli, chip: &ChipSpec) -> Result<ProgrammerSession> {
    let mut session = if cli.mock {
        let mut mock = MockProgrammer::for_chip(chip)?;
        if !cli.erased {
            mock.fill_pattern();
        }
        ProgrammerSession::new(Box::new(mock))
    } else {
        let programmer =
            omniprog_transport::open_with(cli.driver.into(), cli.device, &cli.profile)?;
        ProgrammerSession::new(programmer)
    };
    apply_cli_channel(cli, &mut session)?;
    apply_cli_vcc(cli, &mut session, Some(chip))?;
    apply_cli_spi_speed(cli, &mut session)?;
    apply_cli_speed_index(cli, &mut session)?;
    apply_cli_xtw3_mode(cli, &mut session)?;
    Ok(session)
}

fn print_report(report: &OperationReport, ok: bool) {
    let status = if ok { "ok" } else { "FAILED" };
    let mut parts = vec![format!(
        "{} {}: 0x{:x}..0x{:x}",
        report.kind.label(),
        status,
        report.target.offset,
        report.target.offset + report.target.len
    )];
    if report.bytes_read > 0 {
        parts.push(format!("read {} B", report.bytes_read));
    }
    if report.bytes_written > 0 {
        parts.push(format!("written {} B", report.bytes_written));
    }
    if report.bytes_erased > 0 {
        parts.push(format!("erased {} B", report.bytes_erased));
    }
    if report.skipped_units > 0 {
        parts.push(format!("skipped {}", report.skipped_units));
    }
    if report.skipped_blank_pages > 0 {
        parts.push(format!(
            "blank pages skipped {} ({} B)",
            report.skipped_blank_pages, report.skipped_blank_bytes
        ));
    }
    if report.verified {
        parts.push("verified".into());
    }
    parts.push(format!("{} ms", report.elapsed_ms));
    if let Some(result) = &report.verify_result {
        println!(
            "verify read buffer: {}",
            format_verify_status(result.read_buffer)
        );
        println!(
            "verify write buffer: {}",
            format_verify_status(result.write_buffer)
        );
    }
    if let Some(mode) = report.differential_mode {
        println!(
            "differential mode: {}",
            match mode {
                DifferentialMode::FullRange => "full-range",
                DifferentialMode::Realtime => "realtime",
            }
        );
    }
    parts.push(format!(
        "spi/i2c txns {}, usb {}",
        report.stats.transactions, report.stats.usb_transfers
    ));
    if report.partial {
        parts.push("CHIP MAY BE PARTIALLY MODIFIED".into());
    }
    println!("{}", parts.join(", "));
    if let Some(crc) = report.verify_crc32 {
        println!("verify readback CRC32=0x{crc:08X}");
    }
    if !report.bad_blocks.is_empty() {
        println!(
            "bad blocks skipped: {}",
            report
                .bad_blocks
                .iter()
                .map(|b| format!("0x{b:x}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if report.ecc_corrected_pages > 0 {
        println!("ECC corrected pages: {}", report.ecc_corrected_pages);
    }
    for note in &report.notes {
        println!("note: {note}");
    }
    if let Some(backup) = &report.backup {
        println!(
            "backup captured: {} main bytes, {} spare bytes, {} blocks",
            backup.main_bytes(),
            backup.spare_bytes(),
            backup.blocks.len()
        );
    }
}

fn format_verify_status(status: BufferVerifyStatus) -> String {
    match status {
        BufferVerifyStatus::NotCovered => "not covered".to_string(),
        BufferVerifyStatus::Match { checked_bytes } => {
            format!("match (checked {checked_bytes} B)")
        }
        BufferVerifyStatus::Mismatch {
            checked_bytes,
            mismatch_bytes,
            first_mismatch,
        } => format!(
            "mismatch ({} B / {} B, first at 0x{:x}: expected 0x{:02x}, got 0x{:02x})",
            mismatch_bytes,
            checked_bytes,
            first_mismatch.offset,
            first_mismatch.expected,
            first_mismatch.actual
        ),
        BufferVerifyStatus::CrcMismatch {
            checked_bytes,
            expected_crc32,
            actual_crc32,
        } => format!(
            "mismatch (CRC32 expected 0x{expected_crc32:08x}, chip 0x{actual_crc32:08x}, checked {checked_bytes} B)"
        ),
    }
}

fn save_backup(dir: &Path, report: &OperationReport) -> Result<()> {
    let Some(backup) = &report.backup else {
        return Ok(());
    };
    fs::create_dir_all(dir)?;
    for block in &backup.blocks {
        let path = dir.join(format!("block_{:08x}_{:x}.bin", block.offset, block.len));
        fs::write(&path, &block.main)?;
        if let Some(spare) = &block.spare {
            let spare_path = dir.join(format!(
                "block_{:08x}_{:x}.spare.bin",
                block.offset, block.len
            ));
            fs::write(spare_path, spare)?;
        }
    }
    Ok(())
}

fn finish(outcome: omniprog_core::OperationOutcome, backup_dir: Option<&Path>) -> Result<()> {
    let ok = outcome.result.is_ok();
    print_report(&outcome.report, ok);
    if let Some(dir) = backup_dir {
        save_backup(dir, &outcome.report)?;
    }
    match outcome.result {
        Ok(()) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn resolve_range(
    chip: &ChipSpec,
    offset: u64,
    length: Option<u64>,
    what: &str,
) -> Result<ByteRange> {
    let max = chip.size_bytes.checked_sub(offset).ok_or_else(|| {
        anyhow!(
            "offset 0x{offset:x} is beyond chip size 0x{:x}",
            chip.size_bytes
        )
    })?;
    let len = length.unwrap_or(max);
    let range = ByteRange::new(offset, len);
    range.validate(chip.size_bytes, what)?;
    Ok(range)
}

fn progress_printer() -> impl FnMut(Progress) {
    let mut last = 101u64;
    move |p: Progress| {
        if p.total == 0 {
            return;
        }
        let step = (p.done.min(p.total) * 10 / p.total).min(10);
        if step != last {
            last = step;
            eprintln!("  {}: {}%", p.phase.label(), step * 10);
        }
    }
}

#[cfg(windows)]
fn require_xtw3_cli(cli: &Cli) -> Result<()> {
    if cli.mock {
        bail!("this command requires a real XTW-3 programmer");
    }
    if !matches!(cli.driver, DriverArg::Xtw3) {
        bail!("this command requires --driver xtw3");
    }
    Ok(())
}

#[cfg(windows)]
fn open_xtw3_device(cli: &Cli) -> Result<omniprog_transport::xtw3::Xtw3Programmer> {
    require_xtw3_cli(cli)?;
    Ok(omniprog_transport::xtw3::open_device(cli.device)?)
}

#[cfg(windows)]
fn xtw3_onboard_read(cli: &Cli, out: &std::path::Path, length: u64) -> Result<()> {
    let len =
        u32::try_from(length).map_err(|_| anyhow!("onboard read length exceeds 32-bit range"))?;
    if len > omniprog_transport::xtw3::OFFLINE_MAX_BYTES {
        bail!(
            "onboard read length 0x{len:X} exceeds {} MiB limit",
            omniprog_transport::xtw3::OFFLINE_MAX_BYTES / (1024 * 1024)
        );
    }
    let mut device = open_xtw3_device(cli)?;
    let cancel = omniprog_core::CancelToken::new();
    let mut progress = progress_printer();
    let data = device.read_offline_image(len, &cancel, &mut progress)?;
    fs::write(out, &data).with_context(|| format!("write {}", out.display()))?;
    let crc = crc32(&data);
    println!(
        "XTW-3 onboard read 0x{len:X} bytes, CRC32=0x{crc:08X} -> {}",
        out.display()
    );
    Ok(())
}

#[cfg(not(windows))]
fn xtw3_onboard_read(_cli: &Cli, _out: &std::path::Path, _length: u64) -> Result<()> {
    bail!("XTW-3 onboard commands are only available on Windows")
}

#[cfg(windows)]
fn xtw3_onboard_write(cli: &Cli, input: &std::path::Path) -> Result<()> {
    let data = fs::read(input).with_context(|| format!("read {}", input.display()))?;
    let mut device = open_xtw3_device(cli)?;
    let cancel = omniprog_core::CancelToken::new();
    let mut progress = progress_printer();
    device.write_offline_image(&data, &cancel, &mut progress)?;
    println!(
        "XTW-3 onboard wrote {} bytes from {}",
        data.len(),
        input.display()
    );
    Ok(())
}

#[cfg(not(windows))]
fn xtw3_onboard_write(_cli: &Cli, _input: &std::path::Path) -> Result<()> {
    bail!("XTW-3 onboard commands are only available on Windows")
}

#[cfg(windows)]
fn xtw3_onboard_verify(cli: &Cli, input: &std::path::Path) -> Result<()> {
    let data = fs::read(input).with_context(|| format!("read {}", input.display()))?;
    let mut device = open_xtw3_device(cli)?;
    let cancel = omniprog_core::CancelToken::new();
    let mut progress = progress_printer();
    device.verify_offline_image(&data, &cancel, &mut progress)?;
    println!(
        "XTW-3 onboard verify passed: {} bytes match {}",
        data.len(),
        input.display()
    );
    Ok(())
}

#[cfg(not(windows))]
fn xtw3_onboard_verify(_cli: &Cli, _input: &std::path::Path) -> Result<()> {
    bail!("XTW-3 onboard commands are only available on Windows")
}

#[cfg(windows)]
fn xtw3_config_upload(cli: &Cli, input: &std::path::Path) -> Result<()> {
    let data = fs::read(input).with_context(|| format!("read {}", input.display()))?;
    if data.len() > omniprog_transport::xtw3::OFFLINE_CONFIG_MAX_BYTES {
        bail!(
            "configuration blob is {} bytes; XTW-3 command 0x44 accepts at most {} bytes",
            data.len(),
            omniprog_transport::xtw3::OFFLINE_CONFIG_MAX_BYTES
        );
    }
    let mut device = open_xtw3_device(cli)?;
    device.upload_offline_config(&data)?;
    println!(
        "XTW-3 offline project configuration uploaded ({} bytes)",
        data.len()
    );
    Ok(())
}

#[cfg(not(windows))]
fn xtw3_config_upload(_cli: &Cli, _input: &std::path::Path) -> Result<()> {
    bail!("XTW-3 onboard commands are only available on Windows")
}

fn run(cli: &Cli) -> Result<()> {
    let db = load_db(cli)?;
    match cli.command.clone() {
        Command::Diag { action } => match action {
            DiagAction::Usb => {
                let devices = omniprog_transport::inspect_usb_devices()?;
                if devices.is_empty() {
                    println!("no known QinHeng programmer devices found (1a86:1001 or 1a86:5512)");
                }
                for device in &devices {
                    println!(
                        "{} ({:04x}:{:04x}) at bus {} address {}",
                        device.display_name(),
                        device.vendor_id,
                        device.product_id,
                        device.bus,
                        device.address
                    );
                    println!("  type: {}", device.kind);
                    if let Some(manufacturer) = &device.manufacturer {
                        println!("  manufacturer: {manufacturer}");
                    }
                    if let Some(serial) = &device.serial {
                        println!("  serial: {serial}");
                    }
                    if let Some(speed) = &device.speed {
                        println!("  speed: {speed}");
                    }
                    if let Some(node) = &device.node {
                        println!(
                            "  node: {} mode {:04o} uid:{} gid:{} open-rw:{}",
                            node.path.display(),
                            node.mode,
                            node.uid,
                            node.gid,
                            if node.can_open_rw { "yes" } else { "no" }
                        );
                        if let Some(err) = &node.open_error {
                            println!("    open error: {err}");
                        }
                    } else if let Some(node) = &device.device_node {
                        println!("  node: {} (missing)", node.display());
                    }
                    for iface in &device.interfaces {
                        println!(
                            "  interface {}: class {:02x}/{:02x}/{:02x} driver {} endpoints [{}]",
                            iface.number,
                            iface.class,
                            iface.subclass,
                            iface.protocol,
                            iface.driver.as_deref().unwrap_or("none"),
                            iface.endpoints.join(", ")
                        );
                    }
                    for hint in omniprog_transport::device_hints(device) {
                        println!("  hint: {hint}");
                    }
                }
                Ok(())
            }
            DiagAction::ProbeXtw5 => {
                let probe = omniprog_transport::probe_readonly(cli.device)?;
                println!(
                    "{} ({:04x}:{:04x}) at bus {} address {}",
                    probe.product,
                    omniprog_transport::diag::VID_QINHENG,
                    omniprog_transport::diag::PID_XTW5,
                    probe.bus,
                    probe.address
                );
                if let Some(manufacturer) = &probe.manufacturer {
                    println!("  manufacturer: {manufacturer}");
                }
                if let Some(serial) = &probe.usb_serial {
                    println!("  usb serial: {serial}");
                }
                println!("  firmware: {}", probe.firmware);
                println!("  model: {}", probe.model);
                println!("  device serial: {}", probe.device_serial);
                println!(
                    "  interface {} claimed; bulk OUT 0x{:02x}, bulk IN 0x{:02x}",
                    probe.interface_number, probe.endpoint_out, probe.endpoint_in
                );
                if probe.boot_mode {
                    println!("  mode: BOOT firmware detected (no BOOT commands sent)");
                } else {
                    println!("  mode: normal application firmware");
                }
                println!(
                    "  note: read-only probe; no chip, channel, speed, voltage or BOOT command was sent"
                );
                Ok(())
            }
        },
        Command::Devices => {
            let backend: DriverBackend = cli.driver.into();
            let devices = omniprog_transport::list_devices_with(backend)?;
            if devices.is_empty() {
                println!("no {} devices found", backend.combo_label());
            }
            for d in devices {
                println!("[{}] {} — {}", d.index, d.name, d.detail);
            }
            Ok(())
        }
        Command::Info => {
            if cli.mock {
                bail!("info requires a real programmer");
            }
            let session = ProgrammerSession::new(omniprog_transport::open_with(
                cli.driver.into(),
                cli.device,
                &cli.profile,
            )?);
            let info = session.info();
            println!("{} — {}", info.name, info.detail);
            println!("id={}", info.id);
            Ok(())
        }
        Command::Chips {
            query,
            family,
            limit,
        } => {
            let family = family
                .as_deref()
                .map(|f| match f.to_ascii_lowercase().as_str() {
                    "nor" | "spi_nor" => Ok(ChipFamily::SpiNor),
                    "i2c" | "24xx" => Ok(ChipFamily::I2cEeprom),
                    "mw" | "microwire" | "93xx" => Ok(ChipFamily::Microwire),
                    "nand" | "spi_nand" => Ok(ChipFamily::SpiNand),
                    "spieeprom25" | "25eeprom" | "25xx" => Ok(ChipFamily::SpiEeprom25),
                    "spieeprom95" | "95eeprom" | "95xx" => Ok(ChipFamily::SpiEeprom95),
                    "dataflash45" | "dataflash" | "45xx" => Ok(ChipFamily::DataFlash45),
                    "swd" | "swd_arm" | "swdarm" | "arm" => Ok(ChipFamily::SwdArm),
                    other => Err(anyhow!("unknown family '{other}'")),
                })
                .transpose()?;
            let matches = db.search(query.as_deref().unwrap_or(""), family);
            println!(
                "{} matching chips (database: {})",
                matches.len(),
                db.source()
            );
            for chip in matches.iter().take(limit) {
                println!(
                    "[{}] {:<12} {:<14} {:<10} {:<12} id={} wr={}",
                    chip.id,
                    chip.manufacturer,
                    chip.name,
                    chip.family.label(),
                    chip.voltage.label(),
                    chip.jedec_id
                        .map(|id| format!("{:02X}{:02X}{:02X}", id[0], id[1], id[2]))
                        .unwrap_or_else(|| "-".into()),
                    if chip.writable { "yes" } else { "no" }
                );
            }
            Ok(())
        }
        Command::Detect { kind } => {
            let mut session = if cli.mock {
                let sample = mock_sample(&kind)?;
                let mut mock = MockProgrammer::for_chip(&sample)?;
                if !cli.erased {
                    mock.fill_pattern();
                }
                ProgrammerSession::new(Box::new(mock))
            } else {
                ProgrammerSession::new(omniprog_transport::open_with(
                    cli.driver.into(),
                    cli.device,
                    &cli.profile,
                )?)
            };
            apply_cli_channel(cli, &mut session)?;
            apply_cli_vcc(cli, &mut session, None)?;
            apply_cli_spi_speed(cli, &mut session)?;
            apply_cli_speed_index(cli, &mut session)?;
            apply_cli_xtw3_mode(cli, &mut session)?;
            let result = match kind.to_ascii_lowercase().as_str() {
                "nand" | "spi-nand" => session.detect_nand(&db)?,
                _ => session.detect_nor(&db)?,
            };
            println!(
                "detected {} id={}",
                result.family.label(),
                result
                    .id
                    .as_ref()
                    .map(|id| id
                        .iter()
                        .map(|b| format!("{b:02X}"))
                        .collect::<Vec<_>>()
                        .join(" "))
                    .unwrap_or_else(|| "-".into())
            );
            for candidate in &result.candidates {
                println!(
                    "candidate [{}] {} ({} {}, {})",
                    candidate.id,
                    candidate.display_name(),
                    candidate.family.label(),
                    candidate.voltage.label(),
                    omniprog_core::fmt_size(candidate.size_bytes)
                );
            }
            for note in &result.notes {
                println!("note: {note}");
            }
            Ok(())
        }
        Command::ReadId => {
            let chip = select_chip(cli, &db)?;
            let mut session = open_session(cli, &chip)?;
            let bytes = session
                .read_chip_id(&chip)
                .with_context(|| format!("read ID of {}", chip.name))?;
            println!(
                "chip ID: {} ({} bytes)",
                bytes
                    .iter()
                    .map(|b| format!("{b:02X}"))
                    .collect::<Vec<_>>()
                    .join(" "),
                bytes.len()
            );
            if bytes.len() >= 3 {
                println!("ID = 0x{:02X}{:02X}{:02X}", bytes[0], bytes[1], bytes[2]);
            }
            Ok(())
        }
        Command::Sockets => {
            if cli.mock {
                bail!("sockets requires a real programmer (XTW-3 or XTW-5)");
            }
            let chip = match cli.chip.as_deref() {
                Some(_) => Some(select_chip(cli, &db)?),
                None => None,
            };
            let mut session = ProgrammerSession::new(omniprog_transport::open_with(
                cli.driver.into(),
                cli.device,
                &cli.profile,
            )?);
            let info = session.info();
            println!("{} — {}", info.name, info.detail);
            if session.supports_socket_mode() {
                apply_cli_xtw3_mode(cli, &mut session)?;
                let state = session.refresh_socket_status(chip.as_ref())?;
                if state.presence_known {
                    println!(
                        "mode={} ch1={} ch2={}",
                        state.mode.label(),
                        if state.available[0] {
                            "present"
                        } else {
                            "absent"
                        },
                        if state.available[1] {
                            "present"
                        } else {
                            "absent"
                        }
                    );
                } else {
                    println!(
                        "mode={} ch1=unknown ch2=unknown (0x38 returned an empty status; no chip or unsupported firmware)",
                        state.mode.label()
                    );
                }
                return Ok(());
            }
            if session.supports_spi_channel_selection() {
                let state = session.refresh_spi_channel_presence(chip.as_ref())?;
                if let Some(state) = state {
                    println!(
                        "setting={} active={} ch1={} ch2={}",
                        state.setting.label(),
                        spi_channel_label(state.active),
                        if state.available[0] {
                            "present"
                        } else {
                            "absent"
                        },
                        if state.available[1] {
                            "present"
                        } else {
                            "absent"
                        }
                    );
                } else {
                    println!(
                        "ch1=unknown ch2=unknown (0x38 returned a generic ACK; no chip, channels disagree, or unsupported firmware)"
                    );
                }
                return Ok(());
            }
            bail!("socket/channel status query is only supported by the XTW-3 and XTW-5 backends");
        }
        Command::Read {
            out,
            offset,
            length,
            ihex,
            spare_out,
        } => {
            let chip = select_chip(cli, &db)?;
            let range = resolve_range(&chip, offset, length, "read")?;
            let layout = ImageLayout::for_chip(&chip)?;
            let mut buffers = DualBuffer::new(layout)?;
            let mut session = open_session(cli, &chip)?;
            let mut progress = progress_printer();
            let outcome = session.read(&chip, range, &mut buffers, &mut progress);
            finish(outcome, None)?;
            let read = buffers.read_buffer();
            read.save_file(&out, range, ihex)?;
            println!("saved {} bytes to {}", range.len, out.display());
            if let Some(path) = spare_out {
                if !read.has_spare() {
                    bail!("{path:?}: chip has no NAND spare area");
                }
                fs::write(&path, read.spare())?;
                println!(
                    "saved {} spare bytes to {}",
                    read.spare().len(),
                    path.display()
                );
            }
            Ok(())
        }
        Command::Write {
            input,
            offset,
            no_verify,
            slow_verify,
            full,
            differential,
            skip_blank,
            backup_dir,
            serial_number,
            serial_offset,
        } => {
            let chip = select_chip(cli, &db)?;
            let layout = ImageLayout::for_chip(&chip)?;
            let mut buffers = DualBuffer::new(layout)?;
            let mut segments = buffers.write_buffer_mut().load_file(&input, offset)?;
            if let Some(raw) = serial_number {
                let value = parse_num(&raw).map_err(|err| anyhow!(err))?;
                let value = u32::try_from(value)
                    .map_err(|_| anyhow!("--serial-number {raw} exceeds 32 bits"))?;
                let end = serial_offset
                    .checked_add(4)
                    .ok_or_else(|| anyhow!("--serial-offset overflow"))?;
                if end > chip.size_bytes {
                    bail!(
                        "--serial-number range 0x{:X}..0x{:X} exceeds chip size 0x{:X}",
                        serial_offset,
                        end,
                        chip.size_bytes
                    );
                }
                buffers
                    .write_buffer_mut()
                    .write_range(serial_offset, &value.to_le_bytes())?;
                segments.push(ByteRange::new(serial_offset, 4));
                segments = ByteRange::merge(segments);
                println!(
                    "serial number {value} (0x{value:08X}) patched at 0x{serial_offset:X} (4 bytes little-endian)"
                );
            }
            if segments.is_empty() || segments.iter().all(|segment| segment.len == 0) {
                bail!("input file contains no data");
            }
            let differential = !full || differential;
            let mut session = open_session(cli, &chip)?;
            let options = OperationOptions {
                verify: !no_verify,
                fast_verify: !no_verify && !slow_verify && session.supports_fast_verify_chip(&chip),
                preserve_outside: true,
                write_mode: if differential {
                    WriteMode::Differential
                } else {
                    WriteMode::Full
                },
                skip_blank,
            };
            for segment in segments {
                if segment.len == 0 {
                    continue;
                }
                let mut progress = progress_printer();
                let outcome = if differential {
                    session.write_differential_auto(
                        &chip,
                        segment,
                        &mut buffers,
                        options,
                        &mut progress,
                    )
                } else {
                    session.write(&chip, segment, &buffers, options, &mut progress)
                };
                finish(outcome, backup_dir.as_deref())?;
            }
            Ok(())
        }
        Command::Copy {
            from,
            to,
            from_chip,
            to_chip,
            no_verify,
        } => {
            let source_chip = match from_chip.as_deref() {
                Some(selector) => select_chip_selector(selector, &db, cli.mock)?,
                None => select_chip(cli, &db)?,
            };
            let destination_chip = match to_chip.as_deref() {
                Some(selector) => select_chip_selector(selector, &db, cli.mock)?,
                None => source_chip.clone(),
            };
            let mut session = open_session(cli, &source_chip)?;
            let mut progress = progress_printer();
            let outcome = session.production_copy(
                &source_chip,
                &destination_chip,
                from,
                to,
                !no_verify,
                &mut progress,
            );
            finish(outcome, None)
        }
        Command::Erase {
            offset,
            length,
            preserve_outside,
            backup_dir,
        } => {
            let chip = select_chip(cli, &db)?;
            let range = resolve_range(&chip, offset, length, "erase")?;
            let options = OperationOptions {
                verify: false,
                fast_verify: false,
                preserve_outside,
                write_mode: WriteMode::Full,
                skip_blank: false,
            };
            let mut session = open_session(cli, &chip)?;
            let mut progress = progress_printer();
            let outcome = session.erase(&chip, range, options, &mut progress);
            finish(outcome, backup_dir.as_deref())
        }
        Command::Verify {
            input,
            offset,
            slow_verify,
        } => {
            let chip = select_chip(cli, &db)?;
            let layout = ImageLayout::for_chip(&chip)?;
            let mut buffers = DualBuffer::new(layout)?;
            let segments = buffers.write_buffer_mut().load_file(&input, offset)?;
            let mut session = open_session(cli, &chip)?;
            let fast_verify = !slow_verify && session.supports_fast_verify_chip(&chip);
            for segment in segments {
                let mut progress = progress_printer();
                let outcome = session.verify_with_options(
                    &chip,
                    segment,
                    &buffers,
                    fast_verify,
                    &mut progress,
                );
                finish(outcome, None)?;
            }
            Ok(())
        }
        Command::BlankCheck {
            offset,
            length,
            pattern,
        } => {
            let chip = select_chip(cli, &db)?;
            let range = resolve_range(&chip, offset, length, "blank check")?;
            let mut session = open_session(cli, &chip)?;
            let mut progress = progress_printer();
            let outcome = match pattern.as_deref().map(parse_pattern).transpose()? {
                None | Some(MemoryPattern::Byte(0xFF)) => {
                    session.blank_check(&chip, range, &mut progress)
                }
                Some(pattern) => session.pattern_check(&chip, range, pattern, &mut progress),
            };
            finish(outcome, None)
        }
        Command::Sfdp => {
            let chip = select_chip(cli, &db)?;
            let mut session = open_session(cli, &chip)?;
            let sfdp = session.read_sfdp(&chip)?;
            println!(
                "SFDP {}.{}: density={:?}, address_bytes={:?}, page_size={}, sector_map={}",
                sfdp.major,
                sfdp.minor,
                sfdp.density_bytes,
                sfdp.address_bytes,
                sfdp.page_size,
                sfdp.has_sector_map
            );
            for op in &sfdp.erase_ops {
                println!("  erase opcode 0x{:02x}: {} bytes", op.opcode, op.size);
            }
            for p in &sfdp.params {
                println!(
                    "  table 0x{:04x}: revision {}.{}, {} dwords at 0x{:x}",
                    p.id, p.major, p.minor, p.length_dwords, p.pointer
                );
            }
            let refined = sfdp.apply_to_chip(&chip)?;
            println!(
                "database + SFDP: {} ({})",
                refined.display_name(),
                refined
                    .erase_map()
                    .map(|m| format!("{} erase bands", m.bands().len()))
                    .unwrap_or_else(|| "-".into())
            );
            Ok(())
        }
        Command::Preview {
            mode,
            offset,
            length,
            no_preserve,
        } => {
            let chip = select_chip(cli, &db)?;
            let range = resolve_range(&chip, offset, length, "preview")?;
            let mode = match mode {
                PreviewMode::Write => PlanMode::Write,
                PreviewMode::Erase => PlanMode::Erase,
            };
            let preview = omniprog_core::plan::PlanPreview::for_range(
                &chip,
                mode,
                range,
                !no_preserve,
                true,
            )?;
            println!(
                "{} range 0x{:x}..0x{:x}: {} affected units, {} bytes in units, backup ~{} B, program ~{} B, verify ~{} B",
                match mode {
                    PlanMode::Write => "write",
                    PlanMode::Erase => "erase",
                },
                preview.target.offset,
                preview.target.offset + preview.target.len,
                preview.affected_units,
                preview.unit_bytes,
                preview.backup_bytes,
                preview.program_bytes_estimate,
                preview.verify_bytes_estimate
            );
            for note in &preview.notes {
                println!("note: {note}");
            }
            Ok(())
        }
        Command::Bench { size, offset } => {
            let chip = select_chip(cli, &db)?;
            let range = resolve_range(&chip, offset, size, "bench")?;
            let layout = ImageLayout::for_chip(&chip)?;
            let mut buffers = DualBuffer::new(layout)?;
            let mut session = open_session(cli, &chip)?;
            let mut progress = |_p: Progress| {};
            let started = Instant::now();
            let outcome = session.read(&chip, range, &mut buffers, &mut progress);
            let wall = started.elapsed();
            let report = outcome.report.clone();
            let ok = outcome.result.is_ok();
            finish(outcome, None)?;
            let seconds = wall.as_secs_f64();
            if seconds > 0.0 && ok {
                let mib = report.bytes_read as f64 / (1024.0 * 1024.0);
                println!(
                    "wall {:.3} s: {:.3} MiB/s ({:.0} KiB/s), usb={}, txns={}",
                    seconds,
                    mib / seconds,
                    report.bytes_read as f64 / 1024.0 / seconds,
                    report.stats.usb_transfers,
                    report.stats.transactions
                );
            }
            Ok(())
        }
        Command::SpiTrain => {
            let chip = select_chip(cli, &db)?;
            let mut session = open_session(cli, &chip)?;
            let supports_speed = session.supports_spi_training();
            let supports_index = session.supports_spi_speed_index_training();
            if !supports_speed && !supports_index {
                bail!("spi-train is supported by the XTW-5, XTW100, CH347 and EZP2025 backends");
            }
            let mut progress = progress_printer();
            let mut log = |line: String| println!("{line}");
            if supports_index {
                let result = session.train_spi_speed_index(&chip, &mut log, &mut progress)?;
                println!(
                    "training reference: 0x{:X}..0x{:X} ({} bytes), CRC32=0x{:08X}",
                    result.reference_offset,
                    result.reference_offset + result.reference_len,
                    result.reference_len,
                    result.reference_crc32
                );
                for attempt in &result.attempts {
                    println!(
                        "  {}: {} ({}/{} reads{})",
                        attempt.label,
                        if attempt.passed { "PASS" } else { "FAIL" },
                        attempt.matched_reads,
                        attempt.total_reads,
                        attempt
                            .error
                            .as_deref()
                            .map(|err| format!(", {err}"))
                            .unwrap_or_default()
                    );
                }
                println!(
                    "selected EZP2025 programming speed: {} (index {})",
                    result.best_label, result.best_index
                );
                return Ok(());
            }
            let result = session.train_spi_speed(&chip, &mut log, &mut progress)?;
            println!(
                "training reference: 0x{:X}..0x{:X} ({} bytes), CRC32=0x{:08X}",
                result.reference_offset,
                result.reference_offset + result.reference_len,
                result.reference_len,
                result.reference_crc32
            );
            for attempt in &result.attempts {
                let label = if attempt.read_boost {
                    format!("36 MHz ({} + read boost)", attempt.speed.label())
                } else {
                    attempt.speed.label().to_string()
                };
                println!(
                    "  {}: {} ({}/{} reads{})",
                    label,
                    if attempt.passed { "PASS" } else { "FAIL" },
                    attempt.matched_reads,
                    attempt.total_reads,
                    attempt
                        .error
                        .as_deref()
                        .map(|err| format!(", {err}"))
                        .unwrap_or_default()
                );
            }
            if result.best_read_boost {
                println!(
                    "selected SPI configuration: {} + read boost (36 MHz)",
                    result.best_speed.label()
                );
            } else {
                println!("selected SPI speed: {}", result.best_speed.label());
            }
            Ok(())
        }
        Command::Crc32 {
            input,
            offset,
            length,
        } => {
            if let Some(path) = input {
                let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
                println!(
                    "CRC32 0x{:08X}  {} ({} bytes)",
                    crc32(&bytes),
                    path.display(),
                    bytes.len()
                );
                return Ok(());
            }
            let chip = select_chip(cli, &db)?;
            let range = resolve_range(&chip, offset, length, "crc32")?;
            let layout = ImageLayout::for_chip(&chip)?;
            let mut buffers = DualBuffer::new(layout)?;
            let mut session = open_session(cli, &chip)?;
            let mut progress = progress_printer();
            let outcome = session.read(&chip, range, &mut buffers, &mut progress);
            finish(outcome, None)?;
            let value = buffers.read_buffer().crc32_range(range)?;
            println!(
                "CRC32 0x{value:08X}  range 0x{:X}..0x{:X} ({} bytes)",
                range.offset,
                range.offset + range.len,
                range.len
            );
            Ok(())
        }
        Command::Xtw3OnboardRead { out, length } => xtw3_onboard_read(cli, &out, length),
        Command::Xtw3OnboardWrite { input } => xtw3_onboard_write(cli, &input),
        Command::Xtw3OnboardVerify { input } => xtw3_onboard_verify(cli, &input),
        Command::Xtw3ConfigUpload { input } => xtw3_config_upload(cli, &input),
        Command::Fuse { action } => {
            let chip = select_chip(cli, &db)?;
            let mut session = open_session(cli, &chip)?;
            if !session.supports_fuse_lock() {
                bail!("fuse operations are only supported by the EZP2025 backend");
            }
            let read_report = |session: &mut ProgrammerSession,
                               len: u8,
                               out: Option<PathBuf>,
                               label: &str|
             -> Result<()> {
                let data = session
                    .read_fuse_bytes(&chip, len)
                    .with_context(|| format!("read {label} bytes of {}", chip.name))?;
                if let Some(path) = out {
                    fs::write(&path, &data).with_context(|| format!("write {}", path.display()))?;
                }
                println!(
                    "{label}: {} bytes, CRC32=0x{:08X}",
                    data.len(),
                    crc32(&data)
                );
                println!(
                    "data: {}",
                    data.iter()
                        .map(|b| format!("{b:02X}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                );
                Ok(())
            };
            match action {
                FuseAction::Read { length, out } => read_report(&mut session, length, out, "fuse"),
                FuseAction::LockRead { out } => read_report(&mut session, 1, out, "lock"),
                FuseAction::Write { data, input } => {
                    let bytes = resolve_fuse_data(data, input)?;
                    session
                        .write_fuse_bytes(&chip, &bytes)
                        .with_context(|| format!("write fuse bytes of {}", chip.name))?;
                    println!("fuse bytes written: {} byte(s)", bytes.len());
                    Ok(())
                }
                FuseAction::LockWrite { data, input } => {
                    let bytes = resolve_fuse_data(data, input)?;
                    session
                        .write_lock_bytes(&chip, &bytes)
                        .with_context(|| format!("write lock bytes of {}", chip.name))?;
                    println!("lock bytes written: {} byte(s)", bytes.len());
                    Ok(())
                }
            }
        }
        Command::Security { action } => {
            let chip = select_chip(cli, &db)?;
            match action {
                SecurityAction::Read { register, out } => {
                    let index = register
                        .checked_sub(1)
                        .ok_or_else(|| anyhow!("register number must be >= 1"))?;
                    let mut session = open_session(cli, &chip)?;
                    let data = session
                        .read_security_register(&chip, index)
                        .with_context(|| {
                            format!("read security register {} of {}", register, chip.name)
                        })?;
                    if let Some(path) = out {
                        fs::write(&path, &data.data)
                            .with_context(|| format!("write {}", path.display()))?;
                    }
                    println!(
                        "security register {}: address 0x{:04X}, {} bytes, CRC32=0x{:08X}",
                        data.number,
                        data.address,
                        data.data.len(),
                        crc32(&data.data)
                    );
                    let shown = data.data.len().min(64);
                    println!(
                        "data: {}{}",
                        data.data[..shown]
                            .iter()
                            .map(|b| format!("{b:02X}"))
                            .collect::<Vec<_>>()
                            .join(" "),
                        if shown < data.data.len() { " ..." } else { "" }
                    );
                }
                SecurityAction::Write { register, input } => {
                    let index = register
                        .checked_sub(1)
                        .ok_or_else(|| anyhow!("register number must be >= 1"))?;
                    let bytes =
                        fs::read(&input).with_context(|| format!("read {}", input.display()))?;
                    let mut session = open_session(cli, &chip)?;
                    let data = session
                        .write_security_register(&chip, index, &bytes)
                        .with_context(|| {
                            format!("write security register {} of {}", register, chip.name)
                        })?;
                    println!(
                        "security register {} programmed: address 0x{:04X}, {} bytes, CRC32=0x{:08X}",
                        data.number,
                        data.address,
                        data.data.len(),
                        crc32(&data.data)
                    );
                }
                SecurityAction::Erase { register } => {
                    let index = register
                        .checked_sub(1)
                        .ok_or_else(|| anyhow!("register number must be >= 1"))?;
                    let mut session = open_session(cli, &chip)?;
                    session
                        .erase_security_register(&chip, index)
                        .with_context(|| {
                            format!("erase security register {} of {}", register, chip.name)
                        })?;
                    println!("security register {} erased", register);
                }
            }
            Ok(())
        }
    }
}

fn main() {
    let cli = Cli::parse();
    if let Err(err) = run(&cli) {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spi_speed_accepts_every_step_and_unit_spelling() {
        for speed in SpiSpeed::XTW100_STEPS
            .into_iter()
            .chain(SpiSpeed::CH347_STEPS)
        {
            let label = speed.label();
            assert_eq!(parse_spi_speed(label).unwrap(), speed, "{label}");
            // Label without the space, e.g. "1.125MHz" / "562.5kHz".
            assert_eq!(parse_spi_speed(&label.replace(' ', "")).unwrap(), speed);
        }
        for (raw, expected) in [
            ("36", SpiSpeed::Mhz36),
            ("36 mhz", SpiSpeed::Mhz36),
            ("36M", SpiSpeed::Mhz36),
            ("18", SpiSpeed::Mhz18),
            ("18 mhz", SpiSpeed::Mhz18),
            ("18M", SpiSpeed::Mhz18),
            ("1.125", SpiSpeed::Mhz1_125),
            ("562.5", SpiSpeed::Khz562_5),
            ("562.5k", SpiSpeed::Khz562_5),
            ("562.5KHZ", SpiSpeed::Khz562_5),
            (" 562.5 kHz ", SpiSpeed::Khz562_5),
            ("0.5625 MHz", SpiSpeed::Khz562_5),
            ("562500 hz", SpiSpeed::Khz562_5),
            ("281.25", SpiSpeed::Khz281_25),
            ("281.25k", SpiSpeed::Khz281_25),
            ("281.25kHz", SpiSpeed::Khz281_25),
            ("0.28125Mhz", SpiSpeed::Khz281_25),
            ("281250Hz", SpiSpeed::Khz281_25),
            ("60", SpiSpeed::Mhz60),
            ("60 mhz", SpiSpeed::Mhz60),
            ("30M", SpiSpeed::Mhz30),
            ("15", SpiSpeed::Mhz15),
            ("7.5", SpiSpeed::Mhz7_5),
            ("3.75M", SpiSpeed::Mhz3_75),
            ("1.875", SpiSpeed::Mhz1_875),
            ("937.5", SpiSpeed::Khz937_5),
            ("937.5k", SpiSpeed::Khz937_5),
            ("468.75", SpiSpeed::Khz468_75),
            ("468.75kHz", SpiSpeed::Khz468_75),
        ] {
            assert_eq!(parse_spi_speed(raw).unwrap(), expected, "{raw}");
        }
    }

    #[test]
    fn xtw3_mode_names_parse() {
        assert_eq!(parse_xtw3_mode("normal").unwrap(), SocketMode::Normal);
        assert_eq!(parse_xtw3_mode("普通模式").unwrap(), SocketMode::Normal);
        assert_eq!(parse_xtw3_mode("dual").unwrap(), SocketMode::Dual);
        assert_eq!(parse_xtw3_mode("一拖二模式").unwrap(), SocketMode::Dual);
        assert!(parse_xtw3_mode("sop16").is_err());
        assert!(parse_xtw3_mode("fast").is_err());
    }

    #[test]
    fn ezp_speed_and_fuse_hex_inputs_parse() {
        assert_eq!(parse_speed_index("12MHz").unwrap(), 0);
        assert_eq!(parse_speed_index(" 375khz ").unwrap(), 5);
        assert_eq!(parse_speed_index("95KHz").unwrap(), 7);
        assert_eq!(parse_speed_index("3").unwrap(), 3);
        assert!(parse_speed_index("8").is_err());
        assert!(parse_speed_index("24MHz").is_err());
        assert_eq!(
            parse_hex_bytes("0x01 0A, ff_10").unwrap(),
            vec![0x01, 0x0A, 0xFF, 0x10]
        );
        assert!(parse_hex_bytes("123").is_err());
        assert!(parse_hex_bytes("zz").is_err());
    }

    #[test]
    fn spi_speed_rejects_unknown_values() {
        for raw in [
            "", "12", "0", "562", "281", "140.625", "562.5m", "1_125", "abc", "18 kHz",
        ] {
            assert!(parse_spi_speed(raw).is_err(), "{raw:?}");
        }
    }
}
