// SPDX-License-Identifier: GPL-3.0-or-later
use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use omniprog_core::image::ImageLayout;
use omniprog_core::plan::PlanMode;
use omniprog_core::{
    BufferVerifyStatus, ByteRange, ChipDatabase, ChipFamily, ChipSpec, DifferentialMode,
    DualBuffer, MemoryPattern, OperationOptions, OperationReport, ProgrammerSession, Progress,
    SpiChannelSetting, SpiSpeed, SpiVcc, WriteMode, crc32,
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
    about = "OmniProg-rs command line programmer (CH341A, XTW-5 and mock)"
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
    /// Programmer backend: winusb (CH341A/Zadig), libusb (CH341A libusb-win32), wch (CH341A WCH driver) or xtw5 (XTW-5 WinUSB).
    #[arg(long, global = true, value_enum, default_value = "winusb")]
    driver: DriverArg,
    /// Zero-based USB device index for the selected backend.
    #[arg(long, global = true)]
    device: Option<usize>,
    /// XTW-5 SPI clock in MHz: 18, 9, 4.5, 2.25 or 1.125.
    #[arg(long, global = true)]
    spi_speed: Option<String>,
    /// XTW-5 SPI channel: auto, 0 (SPI1), 1 (SPI2), or SPI1/SPI2.
    #[arg(long, global = true)]
    channel: Option<String>,
    /// XTW-5 SPI VCC override via 0x39: auto, 1.8 or 3.3.
    #[arg(long, global = true)]
    vcc: Option<String>,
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
}

impl From<DriverArg> for DriverBackend {
    fn from(value: DriverArg) -> Self {
        match value {
            DriverArg::WinUsb => DriverBackend::WinUsb,
            DriverArg::Libusb => DriverBackend::Libusb,
            DriverArg::Wch => DriverBackend::Wch,
            DriverArg::Xtw5 => DriverBackend::Xtw5,
        }
    }
}

#[derive(Subcommand, Clone)]
enum Command {
    /// List connected programmer devices for the selected backend.
    Devices,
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
    /// Train the XTW-5 target SPI clock on a 4 KiB non-FF reference segment
    /// and select the highest stable rate for the current wiring/adapter.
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

fn parse_spi_speed(raw: &str) -> Result<SpiSpeed> {
    let normalized = raw.trim().to_ascii_lowercase().replace("mhz", "");
    match normalized.trim() {
        "18" => Ok(SpiSpeed::Mhz18),
        "9" => Ok(SpiSpeed::Mhz9),
        "4.5" => Ok(SpiSpeed::Mhz4_5),
        "2.25" => Ok(SpiSpeed::Mhz2_25),
        "1.125" => Ok(SpiSpeed::Mhz1_125),
        _ => bail!("invalid --spi-speed '{raw}' (use 18, 9, 4.5, 2.25 or 1.125)"),
    }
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
        bail!("--spi-speed is only supported by the XTW-5 backend");
    }
    session
        .set_spi_speed(speed)
        .with_context(|| format!("set XTW-5 SPI speed {}", speed.label()))?;
    println!("XTW-5 SPI speed set to {}", speed.label());
    Ok(())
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
        } => {
            let chip = select_chip(cli, &db)?;
            let layout = ImageLayout::for_chip(&chip)?;
            let mut buffers = DualBuffer::new(layout)?;
            let segments = buffers.write_buffer_mut().load_file(&input, offset)?;
            if segments.is_empty() {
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
            if !session.supports_spi_training() {
                bail!("spi-train is only supported by the XTW-5 backend");
            }
            let mut progress = progress_printer();
            let mut log = |line: String| println!("{line}");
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
