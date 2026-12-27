//! SPI NOR security-register (OTP) profiles and read/write/erase protocol.
//!
//! SPDX-License-Identifier: GPL-3.0-or-later
//! Register layouts and command sequences follow IMSProg's
//! `IMSProg_programmer/dialogsecurity.cpp` (GPL-3.0-or-later), which describes
//! the chip-specific tables used for Winbond/EON/GigaDevice/ISSI/etc. parts.
//! The table in `ALGORITHMS` mirrors IMSProg's `algSettings` and command
//! patterns (addresses, sizes, OTP-mode entry/exit, dummy read byte and
//! three/four-byte addressing). The implementation is independent Rust.

use crate::bus::Programmer;
use crate::control::CancelToken;
use crate::error::{Error, Result};
use crate::model::{ChipFamily, ChipSpec};

/// SPI command pattern for a security-register family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecurityOpcodes {
    /// Read security register; also the read opcode when `otp_mode` is set.
    pub read: u8,
    /// Program/security-register write opcode (0 if unsupported).
    pub write: u8,
    /// Erase security-register opcode (0 if unsupported).
    pub erase: u8,
    /// Enter secured OTP mode (0 if unused).
    pub enter_otp: u8,
    /// Exit secured OTP mode (0 if unused).
    pub exit_otp: u8,
    /// Whether a dummy byte follows the address on read.
    pub read_dummy: bool,
    /// Whether the register is accessed through OTP mode.
    pub otp_mode: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityRegisterSpec {
    /// 1-based display number.
    pub number: u8,
    /// 16-bit register address field used by the read command.
    pub address: u16,
    /// Size in bytes.
    pub size: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityRegisterProfile {
    pub algorithm: u8,
    pub opcodes: SecurityOpcodes,
    /// Enter four-byte address mode before the command.
    pub four_byte: bool,
    /// Erase command writes zero in A15..A08 for whole-bank erase.
    pub erase_all: bool,
    pub registers: Vec<SecurityRegisterSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityRegisterData {
    pub index: usize,
    pub number: u8,
    pub address: u16,
    pub data: Vec<u8>,
}

#[derive(Clone, Copy)]
struct AlgDef {
    otp_mode: bool,
    four_byte: bool,
    erase_all: bool,
    opcode_pattern: u8,
    /// (address, size in 64-byte units)
    registers: &'static [(u16, u8)],
}

const NONE: Option<AlgDef> = None;

const ALGORITHMS: [Option<AlgDef>; 0x22] = [
    NONE,
    // 0x01 Fudan
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0000, 4), (0x0001, 4), (0x0010, 4), (0x0011, 4)],
    }),
    // 0x02 Boya, GigaDevice, Zetta, Puya
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0010, 8), (0x0020, 8), (0x0030, 8)],
    }),
    // 0x03 Winbond, Boya, UCUNDATA, Zetta, Zbit, XMC, Spansion
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0010, 4), (0x0020, 4), (0x0030, 4)],
    }),
    // 0x04 GigaDevice, Boya, UCUNDATA, Zetta, Puya, Zbit, XMC, XTX
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0010, 16), (0x0020, 16), (0x0030, 16)],
    }),
    // 0x05 EON EN25QH32B
    Some(AlgDef {
        otp_mode: true,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 2,
        registers: &[(0x3fd0, 8), (0x3fe0, 8), (0x3ff0, 8)],
    }),
    // 0x06 Winbond, GigaDevice (4-byte addressing)
    Some(AlgDef {
        otp_mode: false,
        four_byte: true,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0010, 4), (0x0020, 4), (0x0030, 4)],
    }),
    // 0x07 UCUNDATA
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0010, 4), (0x0020, 4)],
    }),
    // 0x08 GigaDevice
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: true,
        opcode_pattern: 1,
        registers: &[(0x0000, 4), (0x0001, 4), (0x0002, 4), (0x0003, 4)],
    }),
    // 0x09 GigaDevice
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0020, 16), (0x0030, 16)],
    }),
    // 0x0a Fudan
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: true,
        opcode_pattern: 1,
        registers: &[(0x0000, 16)],
    }),
    // 0x0b GigaDevice
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0000, 8)],
    }),
    // 0x0c Winbond
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0000, 4), (0x0010, 4), (0x0020, 4), (0x0030, 4)],
    }),
    // 0x0d EON EN25QH16B
    Some(AlgDef {
        otp_mode: true,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 2,
        registers: &[(0x1ff0, 8)],
    }),
    // 0x0e Boya (4-byte addressing)
    Some(AlgDef {
        otp_mode: false,
        four_byte: true,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0010, 8), (0x0020, 8), (0x0030, 8)],
    }),
    // 0x0f GigaDevice
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0000, 16), (0x0010, 16)],
    }),
    // 0x10 Fudan, XTX
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: true,
        opcode_pattern: 1,
        registers: &[(0x0000, 4), (0x0001, 4), (0x0002, 4), (0x0003, 4)],
    }),
    // 0x11 ISSI
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 3,
        registers: &[(0x0000, 4), (0x0010, 4), (0x0020, 4), (0x0030, 4)],
    }),
    // 0x12 Fidelix, Zetta
    Some(AlgDef {
        otp_mode: true,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 4,
        registers: &[(0x0000, 8)],
    }),
    // 0x13 CXF
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0040, 4), (0x0080, 4), (0x00c0, 4)],
    }),
    // 0x14 XTX
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0010, 16), (0x0020, 16)],
    }),
    // 0x15 XTX
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0000, 4), (0x0001, 4)],
    }),
    // 0x16 MXIC
    Some(AlgDef {
        otp_mode: true,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 4,
        registers: &[(0x0000, 8)],
    }),
    // 0x17 MXIC
    Some(AlgDef {
        otp_mode: true,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 4,
        registers: &[(0x0000, 1)],
    }),
    // 0x18 MXIC
    Some(AlgDef {
        otp_mode: true,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 4,
        registers: &[(0x0000, 8), (0x0020, 8)],
    }),
    // 0x19 Boya (4-byte addressing)
    Some(AlgDef {
        otp_mode: false,
        four_byte: true,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0010, 16), (0x0020, 16), (0x0030, 16)],
    }),
    // 0x1a GigaDevice (4-byte addressing)
    Some(AlgDef {
        otp_mode: false,
        four_byte: true,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0000, 64)],
    }),
    // 0x1b GigaDevice (4-byte addressing)
    Some(AlgDef {
        otp_mode: false,
        four_byte: true,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0010, 64), (0x0020, 64), (0x0030, 64)],
    }),
    // 0x1c Giantec GT25Q32A
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0000, 16), (0x0004, 16), (0x0008, 16)],
    }),
    // 0x1d Giantec GT25Q64A
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0000, 16), (0x0008, 16), (0x0010, 16)],
    }),
    // 0x1e Pm25LQ032
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 5,
        registers: &[(0x0000, 1)],
    }),
    // 0x1f XTX (4-byte addressing)
    Some(AlgDef {
        otp_mode: false,
        four_byte: true,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0010, 16), (0x0020, 16)],
    }),
    // 0x20 XTX
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0040, 16), (0x0080, 16), (0x00c0, 16)],
    }),
    // 0x21 XTX
    Some(AlgDef {
        otp_mode: false,
        four_byte: false,
        erase_all: false,
        opcode_pattern: 1,
        registers: &[(0x0002, 8), (0x0004, 8), (0x0006, 8)],
    }),
];

fn opcodes_for(pattern: u8) -> Option<SecurityOpcodes> {
    Some(match pattern {
        // Winbond/GigaDevice/Boya/... default security-register commands.
        1 => SecurityOpcodes {
            read: 0x48,
            write: 0x42,
            erase: 0x44,
            enter_otp: 0,
            exit_otp: 0,
            read_dummy: true,
            otp_mode: false,
        },
        // EON: enter OTP mode, use standard read/program/erase, exit with WRDI-like opcode.
        2 => SecurityOpcodes {
            read: 0x03,
            write: 0x02,
            erase: 0x20,
            enter_otp: 0x3a,
            exit_otp: 0x04,
            read_dummy: false,
            otp_mode: true,
        },
        // ISSI.
        3 => SecurityOpcodes {
            read: 0x68,
            write: 0x62,
            erase: 0x64,
            enter_otp: 0,
            exit_otp: 0,
            read_dummy: true,
            otp_mode: false,
        },
        // MXIC/Fidelix/Zetta (no security-register erase opcode).
        4 => SecurityOpcodes {
            read: 0x03,
            write: 0x02,
            erase: 0,
            enter_otp: 0xb1,
            exit_otp: 0xc1,
            read_dummy: false,
            otp_mode: true,
        },
        // PFlash Pm25LQ032 (write uses OTP program opcode, no erase).
        5 => SecurityOpcodes {
            read: 0x4b,
            write: 0xb1,
            erase: 0,
            enter_otp: 0,
            exit_otp: 0,
            read_dummy: false,
            otp_mode: false,
        },
        _ => return None,
    })
}

/// Resolve the SPI NOR security-register profile for a chip. The IMSProg
/// database stores the algorithm selector in `ChipSpec::raw_algorithm`.
pub fn security_register_profile(chip: &ChipSpec) -> Option<SecurityRegisterProfile> {
    if chip.family != ChipFamily::SpiNor {
        return None;
    }
    let def = ALGORITHMS.get(usize::from(chip.raw_algorithm))?.as_ref()?;
    let opcodes = opcodes_for(def.opcode_pattern)?;
    if def.otp_mode != opcodes.otp_mode {
        return None;
    }
    let registers = def
        .registers
        .iter()
        .enumerate()
        .map(|(index, &(address, units))| SecurityRegisterSpec {
            number: index as u8 + 1,
            address,
            size: usize::from(units) * 64,
        })
        .collect();
    Some(SecurityRegisterProfile {
        algorithm: chip.raw_algorithm,
        opcodes,
        four_byte: def.four_byte,
        erase_all: def.erase_all,
        registers,
    })
}

/// Build the read command bytes for a security register.
pub fn security_read_command(profile: &SecurityRegisterProfile, address: u16) -> Vec<u8> {
    let mut cmd = Vec::with_capacity(7);
    cmd.push(profile.opcodes.read);
    if profile.four_byte {
        cmd.push(0x00); // A32..A24
    }
    cmd.push((address >> 8) as u8); // A23..A16
    cmd.push((address & 0xff) as u8); // A15..A08
    cmd.push(0x00); // A07..A00
    if profile.opcodes.read_dummy {
        cmd.push(0x00);
    }
    cmd
}

/// Build the program command bytes for one security-register chunk.
pub fn security_write_command(
    profile: &SecurityRegisterProfile,
    address: u16,
    data: &[u8],
) -> Vec<u8> {
    let mut cmd = security_read_command(profile, address);
    // Replace the read opcode and drop the read-only dummy byte. The address
    // layout is identical for read/program/erase in IMSProg's profile table.
    cmd[0] = profile.opcodes.write;
    if profile.opcodes.read_dummy {
        cmd.pop();
    }
    cmd.extend_from_slice(data);
    cmd
}

/// Build the erase command bytes for one security register.
pub fn security_erase_command(profile: &SecurityRegisterProfile, address: u16) -> Vec<u8> {
    let mut cmd = Vec::with_capacity(6);
    cmd.push(profile.opcodes.erase);
    if profile.four_byte {
        cmd.push(0x00); // A32..A24
    }
    cmd.push((address >> 8) as u8);
    // `erase_all` profiles erase the whole security area by sending zero in
    // the A15..A08 byte regardless of the selected register.
    cmd.push(if profile.erase_all {
        0x00
    } else {
        (address & 0xff) as u8
    });
    cmd.push(0x00);
    cmd
}

fn with_write_phase<T>(
    prog: &mut dyn Programmer,
    f: impl FnOnce(&mut dyn Programmer) -> Result<T>,
) -> Result<T> {
    prog.set_write_phase(true)?;
    let result = f(prog);
    let end = prog.set_write_phase(false);
    match (result, end) {
        (Err(err), _) => Err(err),
        (Ok(_), Err(err)) => Err(err),
        (Ok(value), Ok(())) => Ok(value),
    }
}

fn wait_security_ready(prog: &mut dyn Programmer, cancel: &CancelToken) -> Result<()> {
    const TIMEOUT_MS: u64 = 5_000;
    let started = prog.now();
    loop {
        cancel.check()?;
        let status = prog.spi_transfer(&[0x05], 1)?;
        if status.is_empty() {
            return Err(Error::Protocol(
                "security register status read returned no bytes".into(),
            ));
        }
        if status[0] & 0x01 == 0 {
            return Ok(());
        }
        if prog.now().saturating_sub(started) >= std::time::Duration::from_millis(TIMEOUT_MS) {
            return Err(Error::Timeout {
                phase: "security register operation",
                timeout_ms: TIMEOUT_MS,
            });
        }
        prog.delay(std::time::Duration::from_millis(1));
    }
}

fn security_target(
    prog: &dyn Programmer,
    chip: &ChipSpec,
    index: usize,
) -> Result<(SecurityRegisterProfile, SecurityRegisterSpec)> {
    if !prog.info().capabilities.spi {
        return Err(Error::Unsupported(format!(
            "{} has no SPI bus",
            prog.info().name
        )));
    }
    let profile = security_register_profile(chip).ok_or_else(|| {
        Error::Unsupported(format!(
            "{} ({}) has no supported security-register profile",
            chip.name, chip.manufacturer
        ))
    })?;
    let register = profile.registers.get(index).cloned().ok_or_else(|| {
        Error::InvalidArgument(format!(
            "security register index {index} out of range (chip has {})",
            profile.registers.len()
        ))
    })?;
    Ok((profile, register))
}

/// Program one security register on an SPI NOR chip.
///
/// The data length must match the register size from the chip profile. Each
/// 256-byte page is written with WREN + program opcode + address + data and
/// polled until WIP clears, entering/exiting OTP mode per chunk when required.
pub fn write_security_register(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    index: usize,
    data: &[u8],
    cancel: &CancelToken,
) -> Result<SecurityRegisterData> {
    let (profile, register) = security_target(prog, chip, index)?;
    if data.len() != register.size {
        return Err(Error::InvalidArgument(format!(
            "security register {} data length {} does not match register size {}",
            register.number,
            data.len(),
            register.size
        )));
    }
    if profile.opcodes.write == 0 {
        return Err(Error::Unsupported(format!(
            "{} ({}) security-register profile has no program command",
            chip.name, chip.manufacturer
        )));
    }
    cancel.checkpoint()?;
    if profile.four_byte {
        prog.spi_transfer(&[0xb7], 0)?; // EN4B
    }
    let write_result = with_write_phase(prog, |prog| {
        for (chunk_index, chunk) in data.chunks(256).enumerate() {
            cancel.checkpoint()?;
            if profile.opcodes.otp_mode {
                prog.spi_transfer(&[profile.opcodes.enter_otp], 0)?;
            }
            let step = (|| -> Result<()> {
                prog.spi_transfer(&[0x06], 0)?; // WREN
                let address = register.address.wrapping_add(chunk_index as u16);
                let cmd = security_write_command(&profile, address, chunk);
                prog.spi_transfer(&cmd, 0)?;
                wait_security_ready(prog, cancel)
            })();
            if profile.opcodes.otp_mode {
                let _ = prog.spi_transfer(&[profile.opcodes.exit_otp], 0);
            }
            let _ = prog.spi_transfer(&[0x04], 0); // WRDI
            step?;
        }
        Ok(())
    });
    if profile.four_byte {
        let _ = prog.spi_transfer(&[0xe9], 0); // EX4B
    }
    write_result?;
    Ok(SecurityRegisterData {
        index,
        number: register.number,
        address: register.address,
        data: data.to_vec(),
    })
}

/// Erase one security register on an SPI NOR chip.
pub fn erase_security_register(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    index: usize,
    cancel: &CancelToken,
) -> Result<()> {
    let (profile, register) = security_target(prog, chip, index)?;
    if profile.opcodes.erase == 0 {
        return Err(Error::Unsupported(format!(
            "{} ({}) security-register profile has no erase command",
            chip.name, chip.manufacturer
        )));
    }
    cancel.checkpoint()?;
    if profile.opcodes.otp_mode {
        prog.spi_transfer(&[profile.opcodes.enter_otp], 0)?;
    }
    let erase_result = with_write_phase(prog, |prog| {
        prog.spi_transfer(&[0x06], 0)?; // WREN
        if profile.four_byte {
            prog.spi_transfer(&[0xb7], 0)?; // EN4B
        }
        let cmd = security_erase_command(&profile, register.address);
        prog.spi_transfer(&cmd, 0)?;
        wait_security_ready(prog, cancel)
    });
    if profile.opcodes.otp_mode {
        let _ = prog.spi_transfer(&[profile.opcodes.exit_otp], 0);
    }
    if profile.four_byte {
        let _ = prog.spi_transfer(&[0xe9], 0); // EX4B
    }
    let _ = prog.spi_transfer(&[0x04], 0); // WRDI
    erase_result
}

/// Read a security register from an SPI NOR chip.
///
/// The command sequence enters four-byte addressing and/or OTP mode when the
/// chip profile requires them, issues one read transaction and always attempts
/// to restore the normal operating mode before returning.
pub fn read_security_register(
    prog: &mut dyn Programmer,
    chip: &ChipSpec,
    index: usize,
    cancel: &CancelToken,
) -> Result<SecurityRegisterData> {
    if !prog.info().capabilities.spi {
        return Err(Error::Unsupported(format!(
            "{} has no SPI bus",
            prog.info().name
        )));
    }
    let profile = security_register_profile(chip).ok_or_else(|| {
        Error::Unsupported(format!(
            "{} ({}) has no supported security-register profile",
            chip.name, chip.manufacturer
        ))
    })?;
    let register = profile.registers.get(index).cloned().ok_or_else(|| {
        Error::InvalidArgument(format!(
            "security register index {index} out of range (chip has {})",
            profile.registers.len()
        ))
    })?;
    cancel.checkpoint()?;

    if profile.four_byte {
        prog.spi_transfer(&[0xb7], 0)?; // EN4B
    }
    if profile.opcodes.otp_mode {
        prog.spi_transfer(&[profile.opcodes.enter_otp], 0)?;
    }

    let read_result = (|| {
        let cmd = security_read_command(&profile, register.address);
        let data = prog.spi_transfer(&cmd, register.size)?;
        if data.len() != register.size {
            return Err(Error::Protocol(format!(
                "security register {} read returned {} bytes, expected {}",
                register.number,
                data.len(),
                register.size
            )));
        }
        Ok(data)
    })();

    if profile.opcodes.otp_mode {
        let _ = prog.spi_transfer(&[profile.opcodes.exit_otp], 0);
    }
    if profile.four_byte {
        let _ = prog.spi_transfer(&[0xe9], 0); // EX4B
    }

    let data = read_result?;
    Ok(SecurityRegisterData {
        index,
        number: register.number,
        address: register.address,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn algorithm_table_has_expected_registers() {
        let base = ChipSpec {
            id: 0,
            family: ChipFamily::SpiNor,
            manufacturer: "TEST".into(),
            name: "TEST25Q".into(),
            size_bytes: 64 * 1024,
            voltage: crate::model::Voltage::V3_3,
            jedec_id: None,
            raw_algorithm: 3,
            speed_factor: 0,
            geometry: crate::model::ChipGeometry::Unsupported {
                reason: "test".into(),
            },
            writable: true,
            source: "test".into(),
            metadata: Vec::new(),
        };
        let profile = security_register_profile(&base).unwrap();
        assert_eq!(profile.registers.len(), 3);
        assert!(profile.registers.iter().all(|r| r.size == 256));
        assert_eq!(profile.opcodes.read, 0x48);
        assert_eq!(profile.opcodes.write, 0x42);
        assert_eq!(profile.opcodes.erase, 0x44);
        assert!(profile.opcodes.read_dummy);
        assert_eq!(
            security_read_command(&profile, 0x0010),
            vec![0x48, 0x00, 0x10, 0x00, 0x00]
        );
        assert_eq!(
            security_write_command(&profile, 0x0011, &[0xAA, 0x55]),
            vec![0x42, 0x00, 0x11, 0x00, 0xAA, 0x55]
        );
        assert_eq!(
            security_erase_command(&profile, 0x0010),
            vec![0x44, 0x00, 0x10, 0x00]
        );
    }
}
