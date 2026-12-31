//! Parser for the IMSProg 68-byte fixed-record chip database.
//!
//! SPDX-License-Identifier: GPL-3.0-or-later
//! Record layout and semantics were derived from IMSProg's
//! `IMSProg_programmer/mainwindow.cpp` (`MainWindow::progInit`) and README.

use crate::error::{Error, Result};
use crate::model::{
    ChipFamily, ChipGeometry, ChipSpec, EraseBand, EraseMap, EraseOp, FourByteStyle,
    I2cHighAddress, NorAddressing, Voltage,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

pub const RECORD_SIZE: usize = 0x44;
pub const BUNDLED_DB: &[u8] = include_bytes!("../../../data/IMSProg.Dat");
pub const IMPORTED_DB: &[u8] = include_bytes!("../../../data/chips_imported.tsv");
pub const CORRECTIONS_DB: &[u8] = include_bytes!("../../../data/chip_corrections.tsv");

#[derive(Debug, Clone)]
pub struct ChipDatabase {
    chips: Vec<ChipSpec>,
    source: String,
}

static BUNDLED: OnceLock<ChipDatabase> = OnceLock::new();
static BUNDLED_LOCK: Mutex<()> = Mutex::new(());

impl ChipDatabase {
    /// Returns the bundled database. Parsing/merging the legacy records and
    /// public overlay is expensive (especially in debug builds), so the
    /// immutable result is built once per process and cloned for each caller.
    pub fn bundled() -> Result<Self> {
        if let Some(db) = BUNDLED.get() {
            return Ok(db.clone());
        }
        let _guard = BUNDLED_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(db) = BUNDLED.get() {
            return Ok(db.clone());
        }
        let db = Self::load_bundled()?;
        let _ = BUNDLED.set(db.clone());
        Ok(db)
    }

    fn load_bundled() -> Result<Self> {
        let mut legacy = Self::parse(BUNDLED_DB, "bundled IMSProg.Dat")?;
        let mut imported = parse_imported(IMPORTED_DB)?;
        apply_corrections(&mut legacy.chips, CORRECTIONS_DB)?;
        apply_corrections(&mut imported, CORRECTIONS_DB)?;
        let mut groups: Vec<Vec<ChipSpec>> = Vec::new();
        let mut index: HashMap<DedupKey, usize> = HashMap::new();
        for chip in legacy.chips.into_iter().chain(imported) {
            let key = dedup_key(&chip);
            if let Some(&slot) = index.get(&key) {
                groups[slot].push(chip);
            } else {
                let slot = groups.len();
                index.insert(key, slot);
                groups.push(vec![chip]);
            }
        }
        // Same JEDEC ID + size + model name with conflicting source voltage:
        // keep one entry (legacy/explicit record wins) and note the conflict.
        // Precompute the normalized model keys per group and compare sets so
        // the merge scan does not re-normalize model names in an O(n^2) loop
        // (which is especially slow in debug builds with the large overlay).
        let mut group_keys: Vec<HashSet<ModelKey>> =
            groups.iter().map(|group| group_model_keys(group)).collect();
        let mut left = 0;
        while left < groups.len() {
            let mut right = left + 1;
            while right < groups.len() {
                if !group_keys[left].is_disjoint(&group_keys[right]) {
                    let moved = groups.remove(right);
                    let moved_keys = group_keys.remove(right);
                    groups[left].extend(moved);
                    group_keys[left].extend(moved_keys);
                } else {
                    right += 1;
                }
            }
            left += 1;
        }
        let mut chips = Vec::with_capacity(groups.len());
        for group in groups {
            let mut chip = merge_group(group);
            chip.id = chips.len();
            chips.push(chip);
        }
        Ok(Self {
            chips,
            source: "bundled IMSProg.Dat + 公开芯片资料".into(),
        })
    }

    pub fn load_file(path: &Path) -> Result<Self> {
        let bytes = fs::read(path)?;
        Self::parse(&bytes, &path.display().to_string())
    }

    pub fn parse(bytes: &[u8], source: &str) -> Result<Self> {
        if !bytes.len().is_multiple_of(RECORD_SIZE) {
            return Err(Error::Database(format!(
                "database size {} is not a multiple of {RECORD_SIZE}",
                bytes.len()
            )));
        }
        let mut chips = Vec::new();
        for (index, record) in bytes.as_chunks::<RECORD_SIZE>().0.iter().enumerate() {
            // A zero record, or a record whose type field is empty, terminates
            // the legacy database just like IMSProg does.
            if record.iter().all(|b| *b == 0) || record[0] == 0 || record[1] == 0 {
                break;
            }
            let chip = parse_record(record, index, source)
                .map_err(|e| Error::Database(format!("record {index}: {e}")))?;
            chips.push(chip);
        }
        if chips.is_empty() {
            return Err(Error::Database("database contains no chips".into()));
        }
        Ok(Self {
            chips,
            source: source.to_string(),
        })
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn chips(&self) -> &[ChipSpec] {
        &self.chips
    }

    pub fn len(&self) -> usize {
        self.chips.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chips.is_empty()
    }

    pub fn get(&self, id: usize) -> Option<&ChipSpec> {
        self.chips.get(id)
    }

    pub fn by_jedec(&self, jedec: [u8; 3]) -> Vec<&ChipSpec> {
        self.chips
            .iter()
            .filter(|c| c.jedec_id == Some(jedec))
            .collect()
    }

    pub fn search(&self, query: &str, family: Option<ChipFamily>) -> Vec<&ChipSpec> {
        self.chips
            .iter()
            .filter(|c| family.is_none_or(|f| c.family == f) && c.search_matches(query))
            .collect()
    }
}

fn c_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

fn read_text_fields(record: &[u8]) -> Result<(String, String, String)> {
    let text = &record[..0x30];
    let comma1 = text
        .iter()
        .position(|b| *b == b',')
        .ok_or_else(|| Error::Database("missing first comma".into()))?;
    let rest = &text[comma1 + 1..];
    let comma2_rel = rest
        .iter()
        .position(|b| *b == b',')
        .ok_or_else(|| Error::Database("missing second comma".into()))?;
    let type_text = c_string(&text[..comma1]);
    let manufacturer = c_string(&rest[..comma2_rel]);
    let name = c_string(&rest[comma2_rel + 1..]);
    if name.is_empty() {
        return Err(Error::Database("chip name is empty".into()));
    }
    Ok((type_text, manufacturer, name))
}

fn parse_record(record: &[u8], id: usize, source: &str) -> Result<ChipSpec> {
    let (_type_text, manufacturer, name) = read_text_fields(record)?;
    let jedec_man = record[0x32];
    let jedec_dev = record[0x31];
    let jedec_cap = record[0x30];
    let jedec_id = if jedec_man != 0 || jedec_dev != 0 || jedec_cap != 0 {
        Some([jedec_man, jedec_dev, jedec_cap])
    } else {
        None
    };
    let size_bytes =
        u32::from_le_bytes([record[0x34], record[0x35], record[0x36], record[0x37]]) as u64;
    let chunk_size = u16::from_le_bytes([record[0x38], record[0x39]]) as u32;
    let family = ChipFamily::from_code(record[0x3A]);
    let algorithm = record[0x3B];
    let speed_factor = u16::from_le_bytes([record[0x3C], record[0x3D]]);
    let addressing_mode = record[0x3E];
    let block_kb = u32::from(record[0x3F]) * 256 * 1024 + u32::from(record[0x40]) * 1024;
    let block_size = u64::from(block_kb);
    let byte42 = record[0x42];
    let voltage = Voltage::from_code(record[0x43]);

    let (geometry, writable) = match family {
        ChipFamily::SpiNor => {
            let addressing = match addressing_mode {
                0 => NorAddressing::ThreeByte,
                m if m & 0x0F == 0 && m >> 4 == 1 => {
                    NorAddressing::FourByte(FourByteStyle::Winbond)
                }
                m if m & 0x0F == 0 && m >> 4 == 2 => {
                    NorAddressing::FourByte(FourByteStyle::Spansion)
                }
                _ => NorAddressing::FourByte(FourByteStyle::Standard),
            };
            if size_bytes == 0 || block_size == 0 || !size_bytes.is_multiple_of(block_size) {
                (
                    ChipGeometry::Unsupported {
                        reason: format!(
                            "invalid NOR geometry (size 0x{size_bytes:x}, erase block 0x{block_size:x})"
                        ),
                    },
                    false,
                )
            } else {
                let erase_map = EraseMap::uniform(size_bytes, block_size)?;
                let erase_ops = crate::model::EraseUnit {
                    offset: 0,
                    len: block_size,
                }
                .opcode()
                .map(|opcode| {
                    vec![crate::model::EraseOp {
                        size: block_size,
                        opcode,
                    }]
                })
                .unwrap_or_default();
                let erase_supported = !erase_ops.is_empty();
                (
                    ChipGeometry::SpiNor {
                        page_size: 256,
                        addressing,
                        erase_map,
                        erase_ops,
                        chip_erase: true,
                    },
                    erase_supported,
                )
            }
        }
        ChipFamily::I2cEeprom => {
            let low = algorithm & 0x0F;
            let (address_bytes, high_address) = match low {
                0x01 => (1, I2cHighAddress::None),
                0x02 => (2, I2cHighAddress::None),
                0x0A => (2, I2cHighAddress::C1025),
                0x0E => (2, I2cHighAddress::C515),
                _ => {
                    return Ok(ChipSpec {
                        id,
                        family,
                        manufacturer,
                        name,
                        size_bytes,
                        voltage,
                        jedec_id,
                        raw_algorithm: algorithm,
                        speed_factor,
                        geometry: ChipGeometry::Unsupported {
                            reason: format!("unknown I2C algorithm code 0x{algorithm:02x}"),
                        },
                        writable: false,
                        source: source.to_string(),
                        metadata: Vec::new(),
                    });
                }
            };
            let page_size = if (1..=4096).contains(&chunk_size) {
                chunk_size
            } else {
                128
            };
            (
                ChipGeometry::I2cEeprom {
                    address_bytes,
                    page_size,
                    device_address_mask: algorithm >> 4,
                    high_address,
                },
                size_bytes > 0,
            )
        }
        ChipFamily::Microwire => {
            let org_bits = match algorithm >> 4 {
                0 => 8,
                1 => 16,
                _ => {
                    return Ok(ChipSpec {
                        id,
                        family,
                        manufacturer,
                        name,
                        size_bytes,
                        voltage,
                        jedec_id,
                        raw_algorithm: algorithm,
                        speed_factor,
                        geometry: ChipGeometry::Unsupported {
                            reason: format!("unknown Microwire organization in 0x{algorithm:02x}"),
                        },
                        writable: false,
                        source: source.to_string(),
                        metadata: Vec::new(),
                    });
                }
            };
            let raw_address_bits: u8 = match algorithm & 0x0F {
                0x7 => 7,
                0x9 => 9,
                0xA => 10,
                0xB => 11,
                other => {
                    return Ok(ChipSpec {
                        id,
                        family,
                        manufacturer,
                        name,
                        size_bytes,
                        voltage,
                        jedec_id,
                        raw_algorithm: algorithm,
                        speed_factor,
                        geometry: ChipGeometry::Unsupported {
                            reason: format!("unknown Microwire address size code 0x{other:x}"),
                        },
                        writable: false,
                        source: source.to_string(),
                        metadata: Vec::new(),
                    });
                }
            };
            // For 16-bit organization IMSProg treats the low nibble as a
            // byte-address width and subtracts one to obtain the word address
            // width (e.g. 0x17 -> 16-bit, 6 address bits for a 93C46).
            let address_bits = if org_bits == 16 {
                raw_address_bits.saturating_sub(1)
            } else {
                raw_address_bits
            };
            (
                ChipGeometry::Microwire {
                    org_bits,
                    address_bits,
                },
                size_bytes > 0,
            )
        }
        ChipFamily::SpiEeprom25 | ChipFamily::SpiEeprom95 => {
            let address_bytes = match algorithm & 0x0F {
                0 => 1u8,
                1 => 2,
                2 => 3,
                other => {
                    return Ok(ChipSpec {
                        id,
                        family,
                        manufacturer,
                        name,
                        size_bytes,
                        voltage,
                        jedec_id,
                        raw_algorithm: algorithm,
                        speed_factor,
                        geometry: ChipGeometry::Unsupported {
                            reason: format!("unknown SPI EEPROM address width code 0x{other:x}"),
                        },
                        writable: false,
                        source: source.to_string(),
                        metadata: Vec::new(),
                    });
                }
            };
            if size_bytes == 0 || chunk_size == 0 || chunk_size > 4096 {
                (
                    ChipGeometry::Unsupported {
                        reason: format!(
                            "invalid SPI EEPROM geometry (size 0x{size_bytes:x}, page {chunk_size})"
                        ),
                    },
                    false,
                )
            } else {
                let a8_command = algorithm & 0x10 != 0;
                let geometry = if family == ChipFamily::SpiEeprom25 {
                    ChipGeometry::SpiEeprom25 {
                        page_size: chunk_size,
                        address_bytes,
                        a8_command,
                        chip_erase: algorithm & 0x20 != 0,
                    }
                } else {
                    ChipGeometry::SpiEeprom95 {
                        page_size: chunk_size,
                        address_bytes,
                        a8_command,
                    }
                };
                (geometry, true)
            }
        }
        ChipFamily::DataFlash45 => {
            let page_size = chunk_size;
            if page_size == 0
                || page_size > 4096
                || size_bytes == 0
                || !size_bytes.is_multiple_of(u64::from(page_size))
            {
                (
                    ChipGeometry::Unsupported {
                        reason: format!(
                            "invalid DataFlash geometry (size 0x{size_bytes:x}, page {page_size})"
                        ),
                    },
                    false,
                )
            } else {
                let pages = size_bytes / u64::from(page_size);
                let computed_bits = if pages <= 1 {
                    1
                } else {
                    (u64::BITS - (pages - 1).leading_zeros()) as u8
                };
                let algorithm_bits = algorithm & 0x0F;
                let page_address_bits = if algorithm_bits >= computed_bits && algorithm_bits <= 16 {
                    algorithm_bits
                } else {
                    computed_bits
                };
                (
                    ChipGeometry::DataFlash45 {
                        page_size,
                        page_address_bits,
                        full_erase: algorithm & 0x10 != 0,
                    },
                    pages > 1,
                )
            }
        }
        ChipFamily::SpiNand => {
            let page_size = if chunk_size != 0 { chunk_size } else { 2048 };
            if !page_size.is_power_of_two()
                || !(512..=16384).contains(&page_size)
                || block_size == 0
                || size_bytes == 0
                || block_size <= u64::from(page_size)
                || !block_size.is_multiple_of(u64::from(page_size))
                || !size_bytes.is_multiple_of(block_size)
            {
                (
                    ChipGeometry::Unsupported {
                        reason: format!(
                            "invalid NAND geometry (size 0x{size_bytes:x}, page {page_size}, block 0x{block_size:x})"
                        ),
                    },
                    false,
                )
            } else {
                let pages_per_block = (block_size / u64::from(page_size)) as u32;
                let ecc_bytes = u32::from(byte42) * 64;
                let oob_size = if ecc_bytes > 0 { ecc_bytes } else { 64 };
                let on_die_ecc = byte42 != 0;
                (
                    ChipGeometry::SpiNand {
                        page_size,
                        oob_size,
                        pages_per_block,
                        ecc_bytes,
                        on_die_ecc,
                    },
                    on_die_ecc,
                )
            }
        }
        other => (
            ChipGeometry::Unsupported {
                reason: format!(
                    "{} chips are not implemented in this version",
                    other.label()
                ),
            },
            false,
        ),
    };

    Ok(ChipSpec {
        id,
        family,
        manufacturer,
        name,
        size_bytes,
        voltage,
        jedec_id,
        raw_algorithm: algorithm,
        speed_factor,
        geometry,
        writable,
        source: source.to_string(),
        metadata: Vec::new(),
    })
}

fn normalize_key_part(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn strip_voltage_annotation(name: &str) -> &str {
    let mut trimmed = name.trim();
    if trimmed.ends_with(')')
        && let Some(pos) = trimmed.rfind('(')
    {
        let inner = trimmed[pos + 1..trimmed.len() - 1].trim();
        let lower = inner.to_ascii_lowercase();
        if lower.ends_with('v') && lower.chars().any(|c| c.is_ascii_digit()) {
            trimmed = trimmed[..pos].trim_end();
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    for suffix in ["_1.8v", "_3.3v", "_5.0v", "_2.5v", "_1.2v", "_1v8", "_3v3"] {
        if lower.ends_with(suffix) {
            return trimmed[..trimmed.len() - suffix.len()].trim_end();
        }
    }
    trimmed
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum DedupKey {
    Jedec {
        family: ChipFamily,
        id: [u8; 3],
        size: u64,
        voltage: Voltage,
    },
    Name {
        family: ChipFamily,
        manufacturer: String,
        name: String,
        size: u64,
    },
}

fn dedup_key(chip: &ChipSpec) -> DedupKey {
    match chip.jedec_id {
        Some(id) => DedupKey::Jedec {
            family: chip.family,
            id,
            size: chip.size_bytes,
            voltage: chip.voltage,
        },
        None => DedupKey::Name {
            family: chip.family,
            manufacturer: normalize_key_part(&chip.manufacturer),
            name: normalize_key_part(&chip.name),
            size: chip.size_bytes,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ModelKey {
    family: ChipFamily,
    jedec_id: [u8; 3],
    size: u64,
    model: String,
}

fn group_model_keys(group: &[ChipSpec]) -> HashSet<ModelKey> {
    group
        .iter()
        .filter_map(|chip| {
            let jedec_id = chip.jedec_id?;
            Some(ModelKey {
                family: chip.family,
                jedec_id,
                size: chip.size_bytes,
                model: normalize_key_part(strip_voltage_annotation(&chip.name)),
            })
        })
        .collect()
}

const SUPPLEMENTAL_ALIAS_PREFIX: &str = "同 ID 别名补充: ";

fn merge_group(group: Vec<ChipSpec>) -> ChipSpec {
    let base_idx = group
        .iter()
        .position(|c| c.writable && c.is_supported())
        .or_else(|| group.iter().position(ChipSpec::is_supported))
        .unwrap_or(0);
    let mut base = group[base_idx].clone();

    // Legacy IMSProg.Dat stores only a generic 64 KiB erase block for SPI NOR
    // and infers 0xD8 from the size. Prefer the public overlay's real erase
    // geometry (32 KiB D8, 64 KiB 0x52/0xDC, chip-erase support, ...), unless
    // the legacy entry carries an explicit datasheet erase correction.
    if base.family == ChipFamily::SpiNor
        && !base
            .metadata
            .iter()
            .any(|line| line.starts_with("手册校正: erase "))
    {
        let base_model = normalize_key_part(strip_voltage_annotation(&base.name));
        let public_candidates: Vec<&ChipSpec> = group
            .iter()
            .filter(|c| {
                c.family == ChipFamily::SpiNor
                    && c.source
                        .split(" + ")
                        .any(|part| part.trim() == "公开芯片资料")
                    && matches!(
                        &c.geometry,
                        ChipGeometry::SpiNor { erase_ops, .. } if !erase_ops.is_empty()
                    )
            })
            .collect();
        let chosen = public_candidates
            .iter()
            .find(|c| normalize_key_part(strip_voltage_annotation(&c.name)) == base_model)
            .or_else(|| public_candidates.first())
            .copied();
        if let Some(chosen) = chosen {
            base.geometry = chosen.geometry.clone();
            base.writable = chosen.writable;
        }
    }

    // If the preferred entry carries a decorative voltage suffix such as
    // "W25Q256JW(1.8V)" and another alias in the same JEDEC group has the
    // clean model name, use the clean spelling for the combined entry.
    let plain_base = strip_voltage_annotation(&base.name).trim().to_string();
    if plain_base != base.name.trim() {
        let clean_name = group
            .iter()
            .map(|c| c.name.trim())
            .filter(|name| {
                !name.is_empty()
                    && strip_voltage_annotation(name).eq_ignore_ascii_case(&plain_base)
                    && *name == strip_voltage_annotation(name)
            })
            .min_by_key(|name| name.len())
            .map(str::to_string);
        if let Some(name) = clean_name {
            base.name = name;
        }
    }

    let mut voltages = Vec::new();
    for entry in &group {
        if !voltages.contains(&entry.voltage) {
            voltages.push(entry.voltage);
        }
        for part in entry.source.split(" + ") {
            if !base.source.split(" + ").any(|s| s == part) {
                base.source.push_str(" + ");
                base.source.push_str(part);
            }
        }
        for line in &entry.metadata {
            if !base.metadata.contains(line) {
                base.metadata.push(line.clone());
            }
        }
    }

    let base_model = normalize_key_part(strip_voltage_annotation(&base.name));
    let mut aliases = Vec::new();
    for entry in &group {
        // Decorative voltage suffixes (e.g. W25Q256JW(1.8V)) and
        // manufacturer spelling variants (Fudan/FM) are not separate models.
        if normalize_key_part(strip_voltage_annotation(&entry.name)) == base_model {
            continue;
        }
        // Candidate labels are core model codes; a source's manufacturer
        // spelling (including concatenated full company names) is not part of
        // the model name.
        let label = entry.name.trim();
        if !label.is_empty() && !aliases.iter().any(|existing| existing == label) {
            aliases.push(label.to_string());
        }
        for line in &entry.metadata {
            let Some(rest) = line.strip_prefix(SUPPLEMENTAL_ALIAS_PREFIX) else {
                continue;
            };
            let names = rest.split_once('（').map_or(rest, |(head, _)| head);
            for name in names.split(" / ").map(str::trim) {
                if !name.is_empty() && !aliases.iter().any(|existing| existing == name) {
                    aliases.push(name.to_string());
                }
            }
        }
    }
    if !aliases.is_empty() {
        let alias_line = format!("同 ID 别名: {}", aliases.join(" / "));
        if !base.metadata.contains(&alias_line) {
            base.metadata.insert(0, alias_line);
        }
    }
    if voltages.len() > 1 {
        let labels: Vec<&str> = voltages.iter().map(|v| v.label()).collect();
        let conflict = format!(
            "原始记录电压不一致: {}（保留 {}）",
            labels.join(" / "),
            base.voltage.label()
        );
        base.metadata.insert(0, conflict);
    }
    base
}

fn voltage_token(voltage: Voltage) -> &'static str {
    match voltage {
        Voltage::V1_2 => "1.2",
        Voltage::V1_8 => "1.8",
        Voltage::V2_5 => "2.5",
        Voltage::V3_3 => "3.3",
        Voltage::V5_0 => "5.0",
        Voltage::Unknown => "unknown",
    }
}

fn jedec_token(id: Option<[u8; 3]>) -> String {
    id.map(|j| format!("{:02X}{:02X}{:02X}", j[0], j[1], j[2]))
        .unwrap_or_else(|| "-".into())
}

fn set_chip_size(chip: &mut ChipSpec, new_size: u64) -> Result<()> {
    if let ChipGeometry::SpiNor { erase_map, .. } = &mut chip.geometry {
        let block = erase_map
            .bands()
            .first()
            .map(|band| band.unit_size)
            .unwrap_or(0);
        *erase_map = EraseMap::uniform(new_size, block)?;
    } else if let ChipGeometry::SpiNand {
        page_size,
        pages_per_block,
        ..
    } = &chip.geometry
    {
        let block = u64::from(*page_size) * u64::from(*pages_per_block);
        if block == 0 || new_size == 0 || !new_size.is_multiple_of(block) {
            return Err(Error::Database(format!(
                "corrected NAND size {new_size} is not a multiple of block {block}"
            )));
        }
    } else if let ChipGeometry::DataFlash45 { page_size, .. } = &chip.geometry {
        if new_size == 0 || !new_size.is_multiple_of(u64::from(*page_size)) {
            return Err(Error::Database(format!(
                "corrected DataFlash size {new_size} is not a multiple of page {page_size}"
            )));
        }
    } else if matches!(
        chip.geometry,
        ChipGeometry::SpiEeprom25 { .. }
            | ChipGeometry::SpiEeprom95 { .. }
            | ChipGeometry::SwdArm { .. }
    ) && new_size == 0
    {
        return Err(Error::Database(
            "corrected chip size must be non-zero".into(),
        ));
    }
    chip.size_bytes = new_size;
    Ok(())
}

fn apply_corrections(chips: &mut [ChipSpec], bytes: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| Error::Database(format!("corrections table is not UTF-8: {e}")))?;
    for (line_no, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let columns: Vec<&str> = line.split('\t').collect();
        if columns.len() < 8 {
            return Err(Error::Database(format!(
                "corrections line {}: expected 8 tab-separated columns, got {}",
                line_no + 1,
                columns.len()
            )));
        }
        let family = parse_imported_family(columns[0].trim())
            .map_err(|e| Error::Database(format!("corrections line {}: {e}", line_no + 1)))?;
        let manufacturer = columns[1].trim();
        let name = normalize_key_part(strip_voltage_annotation(columns[2].trim()));
        let field = columns[3].trim();
        let expected = columns[4].trim();
        let replacement = columns[5].trim();
        let note = columns[6].trim();
        let source = columns[7].trim();
        for chip in chips.iter_mut() {
            if chip.family != family
                || normalize_key_part(strip_voltage_annotation(&chip.name)) != name
            {
                continue;
            }
            if manufacturer != "*"
                && normalize_key_part(&chip.manufacturer) != normalize_key_part(manufacturer)
            {
                continue;
            }
            if field == "alias" {
                let detail =
                    format!("{SUPPLEMENTAL_ALIAS_PREFIX}{replacement}（{note}; {source}）");
                if !chip.metadata.contains(&detail) {
                    chip.metadata.push(detail);
                }
                continue;
            }
            let current = match field {
                "jedec" => jedec_token(chip.jedec_id),
                "size" => chip.size_bytes.to_string(),
                "voltage" => voltage_token(chip.voltage).to_string(),
                "erase" => match &chip.geometry {
                    ChipGeometry::SpiNor {
                        erase_map,
                        erase_ops,
                        ..
                    } => {
                        let bands = erase_map.bands();
                        if bands.len() == 1
                            && bands[0].start == 0
                            && bands[0].unit_size * bands[0].count == chip.size_bytes
                            && erase_ops.len() == 1
                            && erase_ops[0].size == bands[0].unit_size
                        {
                            format!("{}:{}", bands[0].unit_size, erase_ops[0].opcode)
                        } else {
                            "-".into()
                        }
                    }
                    _ => "-".into(),
                },
                other => {
                    return Err(Error::Database(format!(
                        "corrections line {}: unknown field {other:?}",
                        line_no + 1
                    )));
                }
            };
            if expected != "*" && !expected.eq_ignore_ascii_case(&current) {
                continue;
            }
            let changed = match field {
                "jedec" => {
                    let new = parse_hex_id(replacement)?;
                    let old = chip.jedec_id;
                    chip.jedec_id = new;
                    old != new
                }
                "size" => {
                    let new = replacement.parse::<u64>().map_err(|_| {
                        Error::Database(format!(
                            "corrections line {}: invalid size {replacement:?}",
                            line_no + 1
                        ))
                    })?;
                    let old = chip.size_bytes;
                    if old != new {
                        set_chip_size(chip, new)?;
                    }
                    old != new
                }
                "voltage" => {
                    let new = parse_imported_voltage(replacement).map_err(|e| {
                        Error::Database(format!("corrections line {}: {e}", line_no + 1))
                    })?;
                    let old = chip.voltage;
                    chip.voltage = new;
                    old != new
                }
                "erase" => {
                    let (unit, opcode) = parse_erase_spec(replacement).map_err(|e| {
                        Error::Database(format!("corrections line {}: {e}", line_no + 1))
                    })?;
                    match &mut chip.geometry {
                        ChipGeometry::SpiNor {
                            erase_map,
                            erase_ops,
                            ..
                        } => {
                            if unit == 0
                                || chip.size_bytes == 0
                                || !chip.size_bytes.is_multiple_of(unit)
                            {
                                return Err(Error::Database(format!(
                                    "corrections line {}: erase unit {unit} does not divide chip size {}",
                                    line_no + 1,
                                    chip.size_bytes
                                )));
                            }
                            let new_map = EraseMap::uniform(chip.size_bytes, unit)?;
                            let new_ops = vec![EraseOp { size: unit, opcode }];
                            let changed = *erase_map != new_map || *erase_ops != new_ops;
                            *erase_map = new_map;
                            *erase_ops = new_ops;
                            changed
                        }
                        _ => {
                            return Err(Error::Database(format!(
                                "corrections line {}: erase correction requires SPI NOR geometry",
                                line_no + 1
                            )));
                        }
                    }
                }
                _ => unreachable!(),
            };
            if changed {
                let detail =
                    format!("手册校正: {field} {current} -> {replacement}（{note}; {source}）");
                if !chip.metadata.contains(&detail) {
                    chip.metadata.push(detail);
                }
            }
        }
    }
    Ok(())
}

fn parse_erase_spec(raw: &str) -> Result<(u64, u8)> {
    let (unit_text, opcode_text) = raw
        .split_once(':')
        .ok_or_else(|| Error::Database(format!("invalid erase spec {raw:?}")))?;
    let unit = unit_text
        .trim()
        .parse::<u64>()
        .map_err(|_| Error::Database(format!("invalid erase unit {unit_text:?}")))?;
    let opcode_text = opcode_text.trim();
    let opcode = if let Some(hex) = opcode_text
        .strip_prefix("0x")
        .or_else(|| opcode_text.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16)
    } else {
        opcode_text.parse::<u64>()
    }
    .map_err(|_| Error::Database(format!("invalid erase opcode {opcode_text:?}")))?;
    let opcode = u8::try_from(opcode)
        .map_err(|_| Error::Database(format!("erase opcode {opcode} out of range")))?;
    Ok((unit, opcode))
}

fn parse_hex_id(raw: &str) -> Result<Option<[u8; 3]>> {
    if raw == "-" || raw.is_empty() {
        return Ok(None);
    }
    if raw.len() != 6 {
        return Err(Error::Database(format!("invalid JEDEC ID {raw:?}")));
    }
    let byte = |s: &str| {
        u8::from_str_radix(s, 16).map_err(|_| Error::Database(format!("invalid JEDEC ID {raw:?}")))
    };
    Ok(Some([
        byte(&raw[0..2])?,
        byte(&raw[2..4])?,
        byte(&raw[4..6])?,
    ]))
}

fn arg_value<'a>(args: &'a str, key: &str) -> Option<&'a str> {
    args.split(',').find_map(|part| {
        let (k, v) = part.split_once('=')?;
        (k.trim() == key).then_some(v.trim())
    })
}

fn arg_u64(args: &str, key: &str) -> Result<u64> {
    arg_value(args, key)
        .ok_or_else(|| Error::Database(format!("missing geometry argument {key}")))?
        .parse::<u64>()
        .map_err(|_| Error::Database(format!("invalid geometry argument {key}")))
}

fn parse_imported_family(raw: &str) -> Result<ChipFamily> {
    Ok(match raw {
        "SpiNor" => ChipFamily::SpiNor,
        "I2cEeprom" => ChipFamily::I2cEeprom,
        "Microwire" => ChipFamily::Microwire,
        "SpiEeprom25" => ChipFamily::SpiEeprom25,
        "SpiEeprom95" => ChipFamily::SpiEeprom95,
        "DataFlash45" => ChipFamily::DataFlash45,
        "SpiNand" => ChipFamily::SpiNand,
        "SpiEc" => ChipFamily::SpiEc,
        "SpiFram" => ChipFamily::SpiFram,
        "I2cFram" => ChipFamily::I2cFram,
        "I2cSpd" => ChipFamily::I2cSpd,
        "Avr" => ChipFamily::Avr,
        "Mcu" => ChipFamily::Mcu,
        "SpiStack" => ChipFamily::SpiStack,
        "SwdArm" => ChipFamily::SwdArm,
        other => {
            return Err(Error::Database(format!(
                "unknown imported chip family {other:?}"
            )));
        }
    })
}

fn parse_imported_voltage(raw: &str) -> Result<Voltage> {
    Ok(match raw {
        "1.2" => Voltage::V1_2,
        "1.8" => Voltage::V1_8,
        "2.5" => Voltage::V2_5,
        "3.3" => Voltage::V3_3,
        "5.0" => Voltage::V5_0,
        "unknown" => Voltage::Unknown,
        other => {
            return Err(Error::Database(format!(
                "unknown imported voltage {other:?}"
            )));
        }
    })
}

fn parse_imported_geometry(
    size: u64,
    writable: bool,
    kind: &str,
    args: &str,
) -> Result<(ChipGeometry, bool)> {
    let geometry = match kind {
        "nor" => {
            let page_size = arg_u64(args, "page")?;
            if page_size == 0 || page_size > u64::from(u32::MAX) {
                return Err(Error::Database(format!(
                    "invalid NOR page size {page_size}"
                )));
            }
            let addressing = match arg_value(args, "addr") {
                Some("3byte") => NorAddressing::ThreeByte,
                Some("4std") => NorAddressing::FourByte(FourByteStyle::Standard),
                Some("4winbond") => NorAddressing::FourByte(FourByteStyle::Winbond),
                Some("4spansion") => NorAddressing::FourByte(FourByteStyle::Spansion),
                other => {
                    return Err(Error::Database(format!(
                        "invalid NOR addressing mode {other:?}"
                    )));
                }
            };
            let chip_erase = arg_u64(args, "chip_erase")? != 0;
            let (erase_map, erase_ops) = if let Some(bands_text) = arg_value(args, "bands") {
                let mut bands = Vec::new();
                for part in bands_text.split(';').filter(|part| !part.is_empty()) {
                    let fields: Vec<&str> = part.split(':').collect();
                    if fields.len() != 3 {
                        return Err(Error::Database(format!("invalid NOR erase band {part:?}")));
                    }
                    let parse = |text: &str| -> Result<u64> {
                        text.parse::<u64>().map_err(|_| {
                            Error::Database(format!("invalid NOR erase band number {text:?}"))
                        })
                    };
                    bands.push(EraseBand {
                        start: parse(fields[0])?,
                        unit_size: parse(fields[1])?,
                        count: parse(fields[2])?,
                    });
                }
                let erase_map = EraseMap::from_bands(bands, size)?;
                let ops_text = arg_value(args, "ops")
                    .ok_or_else(|| Error::Database("NOR bands geometry is missing ops".into()))?;
                let mut erase_ops = Vec::new();
                for part in ops_text.split(';').filter(|part| !part.is_empty()) {
                    let Some((size_text, opcode_text)) = part.split_once(':') else {
                        return Err(Error::Database(format!("invalid NOR erase op {part:?}")));
                    };
                    let op_size = size_text.parse::<u64>().map_err(|_| {
                        Error::Database(format!("invalid NOR erase op size {size_text:?}"))
                    })?;
                    let opcode = opcode_text.parse::<u64>().map_err(|_| {
                        Error::Database(format!("invalid NOR erase opcode {opcode_text:?}"))
                    })?;
                    if opcode == 0 || opcode > 255 || op_size == 0 {
                        return Err(Error::Database(format!("invalid NOR erase op {part:?}")));
                    }
                    erase_ops.push(EraseOp {
                        size: op_size,
                        opcode: opcode as u8,
                    });
                }
                for band in erase_map.bands() {
                    if !erase_ops.iter().any(|op| op.size == band.unit_size) {
                        return Err(Error::Database(format!(
                            "NOR erase map unit {} has no erase opcode",
                            band.unit_size
                        )));
                    }
                }
                (erase_map, erase_ops)
            } else {
                let block = arg_u64(args, "block")?;
                let opcode = arg_u64(args, "op")?;
                if opcode > 255 {
                    return Err(Error::Database(format!(
                        "invalid NOR erase opcode {opcode}"
                    )));
                }
                let erase_map = EraseMap::uniform(size, block)?;
                let erase_ops = if opcode == 0 {
                    Vec::new()
                } else {
                    vec![crate::model::EraseOp {
                        size: block,
                        opcode: opcode as u8,
                    }]
                };
                (erase_map, erase_ops)
            };
            ChipGeometry::SpiNor {
                page_size: page_size as u32,
                addressing,
                erase_map,
                erase_ops,
                chip_erase,
            }
        }
        "i2c" => {
            let address_bytes = u8::try_from(arg_u64(args, "addr_bytes")?)
                .map_err(|_| Error::Database("I2C address_bytes out of range".into()))?;
            let page_size = u32::try_from(arg_u64(args, "page")?)
                .map_err(|_| Error::Database("I2C page size out of range".into()))?;
            let device_address_mask = u8::try_from(arg_u64(args, "mask")?)
                .map_err(|_| Error::Database("I2C mask out of range".into()))?;
            let high_address = match arg_value(args, "high") {
                Some("none") => I2cHighAddress::None,
                Some("c1025") => I2cHighAddress::C1025,
                Some("c515") => I2cHighAddress::C515,
                other => {
                    return Err(Error::Database(format!(
                        "invalid I2C high-address mode {other:?}"
                    )));
                }
            };
            ChipGeometry::I2cEeprom {
                address_bytes,
                page_size,
                device_address_mask,
                high_address,
            }
        }
        "mw" => {
            let org_bits = u8::try_from(arg_u64(args, "org")?)
                .map_err(|_| Error::Database("Microwire org out of range".into()))?;
            let address_bits = u8::try_from(arg_u64(args, "addr")?)
                .map_err(|_| Error::Database("Microwire address bits out of range".into()))?;
            ChipGeometry::Microwire {
                org_bits,
                address_bits,
            }
        }
        "nand" => {
            let page_size = u32::try_from(arg_u64(args, "page")?)
                .map_err(|_| Error::Database("NAND page size out of range".into()))?;
            let oob_size = u32::try_from(arg_u64(args, "oob")?)
                .map_err(|_| Error::Database("NAND OOB size out of range".into()))?;
            let pages_per_block = u32::try_from(arg_u64(args, "ppb")?)
                .map_err(|_| Error::Database("NAND pages-per-block out of range".into()))?;
            let ecc_bytes = u32::try_from(arg_u64(args, "ecc")?)
                .map_err(|_| Error::Database("NAND ECC size out of range".into()))?;
            let on_die_ecc = arg_u64(args, "on_die")? != 0;
            let block = u64::from(page_size) * u64::from(pages_per_block);
            if page_size == 0 || pages_per_block == 0 || size == 0 || !size.is_multiple_of(block) {
                return Err(Error::Database(format!(
                    "invalid imported NAND geometry (size={size}, page={page_size}, ppb={pages_per_block})"
                )));
            }
            ChipGeometry::SpiNand {
                page_size,
                oob_size,
                pages_per_block,
                ecc_bytes,
                on_die_ecc,
            }
        }
        "spieeprom25" => {
            let page_size = u32::try_from(arg_u64(args, "page")?)
                .map_err(|_| Error::Database("SPI EEPROM 25xx page size out of range".into()))?;
            let address_bytes = u8::try_from(arg_u64(args, "addr_bytes")?).map_err(|_| {
                Error::Database("SPI EEPROM 25xx address width out of range".into())
            })?;
            if page_size == 0 || !(1..=3).contains(&address_bytes) || size == 0 {
                return Err(Error::Database(format!(
                    "invalid imported SPI EEPROM 25xx geometry (size={size}, page={page_size}, addr_bytes={address_bytes})"
                )));
            }
            ChipGeometry::SpiEeprom25 {
                page_size,
                address_bytes,
                a8_command: arg_u64(args, "a8")? != 0,
                chip_erase: arg_u64(args, "chip_erase")? != 0,
            }
        }
        "spieeprom95" => {
            let page_size = u32::try_from(arg_u64(args, "page")?)
                .map_err(|_| Error::Database("SPI EEPROM 95xx page size out of range".into()))?;
            let address_bytes = u8::try_from(arg_u64(args, "addr_bytes")?).map_err(|_| {
                Error::Database("SPI EEPROM 95xx address width out of range".into())
            })?;
            if page_size == 0 || !(1..=3).contains(&address_bytes) || size == 0 {
                return Err(Error::Database(format!(
                    "invalid imported SPI EEPROM 95xx geometry (size={size}, page={page_size}, addr_bytes={address_bytes})"
                )));
            }
            ChipGeometry::SpiEeprom95 {
                page_size,
                address_bytes,
                a8_command: arg_u64(args, "a8")? != 0,
            }
        }
        "dataflash45" => {
            let page_size = u32::try_from(arg_u64(args, "page")?)
                .map_err(|_| Error::Database("DataFlash page size out of range".into()))?;
            if page_size == 0 || size == 0 || !size.is_multiple_of(u64::from(page_size)) {
                return Err(Error::Database(format!(
                    "invalid imported DataFlash geometry (size={size}, page={page_size})"
                )));
            }
            let pages = size / u64::from(page_size);
            let page_address_bits = match arg_value(args, "page_bits") {
                Some(raw) => raw
                    .parse::<u8>()
                    .map_err(|_| Error::Database(format!("invalid DataFlash page_bits {raw:?}")))?,
                None => {
                    if pages <= 1 {
                        1
                    } else {
                        (u64::BITS - (pages - 1).leading_zeros()) as u8
                    }
                }
            };
            ChipGeometry::DataFlash45 {
                page_size,
                page_address_bits,
                full_erase: arg_u64(args, "full_erase")? != 0,
            }
        }
        "swd" | "swdarm" => {
            let page_size = u32::try_from(arg_u64(args, "page")?)
                .map_err(|_| Error::Database("SWD ARM page size out of range".into()))?;
            if page_size == 0 || size == 0 {
                return Err(Error::Database(format!(
                    "invalid imported SWD ARM geometry (size={size}, page={page_size})"
                )));
            }
            ChipGeometry::SwdArm { page_size }
        }
        "unsupported" => ChipGeometry::Unsupported {
            reason: args.to_string(),
        },
        other => {
            return Err(Error::Database(format!(
                "unknown imported geometry kind {other:?}"
            )));
        }
    };
    let writable = writable && !matches!(geometry, ChipGeometry::Unsupported { .. });
    Ok((geometry, writable))
}

fn unescape_field(raw: &str) -> Result<String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => return Err(Error::Database("dangling escape at end of field".into())),
        }
    }
    Ok(out)
}

/// Parse the public normalized chip overlay generated by
/// `tools/build_chip_db.py`.
pub fn parse_imported(bytes: &[u8]) -> Result<Vec<ChipSpec>> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| Error::Database(format!("imported overlay is not UTF-8: {e}")))?;
    let mut chips = Vec::new();
    for (line_no, line) in text.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let make_err =
            |msg: String| Error::Database(format!("imported overlay line {}: {msg}", line_no + 1));
        let columns: Vec<&str> = line.split('\t').collect();
        if columns.len() != 11 {
            return Err(make_err(format!(
                "expected 11 tab-separated columns, got {}",
                columns.len()
            )));
        }
        let field = |idx: usize| -> Result<String> {
            unescape_field(columns[idx]).map_err(|e| make_err(e.to_string()))
        };
        let source = field(0)?;
        let family = parse_imported_family(&field(1)?).map_err(|e| make_err(e.to_string()))?;
        let manufacturer = field(2)?;
        let name = field(3)?;
        let size_bytes = field(4)?
            .parse::<u64>()
            .map_err(|_| make_err(format!("invalid size {:?}", columns[4])))?;
        let voltage = parse_imported_voltage(&field(5)?).map_err(|e| make_err(e.to_string()))?;
        let jedec_id = parse_hex_id(&field(6)?).map_err(|e| make_err(e.to_string()))?;
        let writable = match field(7)?.as_str() {
            "0" => false,
            "1" => true,
            other => return Err(make_err(format!("invalid writable flag {other:?}"))),
        };
        let kind = field(8)?;
        let args = field(9)?;
        let (geometry, writable) = parse_imported_geometry(size_bytes, writable, &kind, &args)
            .map_err(|e| make_err(e.to_string()))?;
        let metadata_raw = field(10)?;
        let metadata = metadata_raw
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
        chips.push(ChipSpec {
            id: chips.len(),
            family,
            manufacturer,
            name,
            size_bytes,
            voltage,
            jedec_id,
            raw_algorithm: 0,
            speed_factor: 0,
            geometry,
            writable,
            source,
            metadata,
        });
    }
    Ok(chips)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_database_parses() {
        let db = ChipDatabase::parse(BUNDLED_DB, "IMSProg.Dat").unwrap();
        assert_eq!(db.len(), 836, "terminator handling");
        let nor = db
            .chips()
            .iter()
            .filter(|c| c.family == ChipFamily::SpiNor)
            .count();
        assert!(nor > 400, "expected a useful NOR population, got {nor}");
    }

    #[test]
    fn bundled_database_parses_with_public_overlay() {
        let db = ChipDatabase::bundled().unwrap();
        assert_eq!(db.source(), "bundled IMSProg.Dat + 公开芯片资料");

        let imported = parse_imported(IMPORTED_DB).unwrap();
        assert!(
            imported.len() >= 4000,
            "public overlay coverage: {}",
            imported.len()
        );
        assert!(imported.iter().all(|chip| chip.source == "公开芯片资料"));
        let imported_nor = imported
            .iter()
            .filter(|chip| chip.family == ChipFamily::SpiNor)
            .count();
        assert!(
            imported_nor >= 2400,
            "public SPI NOR overlay coverage: {imported_nor}"
        );
        let imported_nor_names: std::collections::HashSet<_> = imported
            .iter()
            .filter(|chip| chip.family == ChipFamily::SpiNor)
            .map(|chip| chip.name.to_ascii_uppercase())
            .collect();
        assert!(
            imported_nor_names.len() >= 2350,
            "public SPI NOR unique names: {}",
            imported_nor_names.len()
        );
        for chip in &imported {
            assert!(
                chip.metadata.iter().any(|line| {
                    line.starts_with("公开来源: ") && line.contains("https://")
                }),
                "missing public provenance: {} {}",
                chip.manufacturer,
                chip.name
            );
        }
        let overlay_text = std::str::from_utf8(IMPORTED_DB).unwrap();
        for term in ["NeoProgrammer", "XTW5", "chiplist.dat", "login.dat"] {
            assert!(
                !overlay_text.contains(term),
                "proprietary term {term:?} leaked into public overlay"
            );
        }

        let nor = db
            .chips()
            .iter()
            .filter(|c| c.family == ChipFamily::SpiNor)
            .count();
        assert!(nor > 900, "expected NOR population, got {nor}");
        let nand = db
            .chips()
            .iter()
            .filter(|c| c.family == ChipFamily::SpiNand)
            .count();
        assert!(nand > 50, "expected NAND records, got {nand}");
        let i2c = db
            .chips()
            .iter()
            .filter(|c| c.family == ChipFamily::I2cEeprom && c.writable)
            .count();
        assert!(i2c > 500, "expected writable I2C EEPROM records, got {i2c}");

        // JEDEC groups must be unique per (family, id, size, voltage).
        let mut jedec_groups = std::collections::HashSet::new();
        for chip in db.chips() {
            if let Some(id) = chip.jedec_id {
                assert!(
                    jedec_groups.insert((chip.family, id, chip.size_bytes, chip.voltage)),
                    "duplicate JEDEC group: {} {} {:02X?}",
                    chip.manufacturer,
                    chip.name,
                    id
                );
            }
        }

        // The legacy and public records for this part merge into one entry.
        let w25q256jw: Vec<_> = db
            .chips()
            .iter()
            .filter(|c| c.jedec_id == Some([0xEF, 0x60, 0x19]))
            .collect();
        assert_eq!(w25q256jw.len(), 1);
        assert!(w25q256jw[0].name.contains("W25Q256JW"));

        let nand_hits = db.search("W25N01GV", Some(ChipFamily::SpiNand));
        assert_eq!(nand_hits.len(), 1);
        assert_eq!(nand_hits[0].jedec_id, Some([0xEF, 0xAA, 0x21]));
        assert!(nand_hits[0].is_nand());
    }

    #[test]
    fn datasheet_corrections_resolve_verified_conflicts() {
        let db = ChipDatabase::bundled().unwrap();

        for (name, expected) in [
            ("M25P20", [0x20, 0x20, 0x12]),
            ("M25P40", [0x20, 0x20, 0x13]),
            ("M25P80", [0x20, 0x20, 0x14]),
        ] {
            let hits: Vec<_> = db
                .chips()
                .iter()
                .filter(|c| c.family == ChipFamily::SpiNor && c.name == name)
                .collect();
            assert_eq!(hits.len(), 1, "{name} should merge into one RDID group");
            assert_eq!(hits[0].jedec_id, Some(expected));
            assert!(hits[0].source.contains("bundled IMSProg.Dat"));
        }

        let xm = db
            .chips()
            .iter()
            .filter(|c| c.name == "XM25QW64C")
            .collect::<Vec<_>>();
        assert_eq!(xm.len(), 1);
        assert_eq!(xm[0].jedec_id, Some([0x20, 0x42, 0x17]));
        assert!(xm[0].source.contains("bundled IMSProg.Dat"));

        // The 90h device ID 012017 is not the 9Fh RDID for S25FL128P.
        assert!(
            db.chips()
                .iter()
                .all(|c| c.jedec_id != Some([0x01, 0x20, 0x17]))
        );
        let s25 = db
            .chips()
            .iter()
            .find(|c| c.family == ChipFamily::SpiNor && c.name == "S25FL128P")
            .expect("S25FL128P");
        assert_eq!(s25.jedec_id, Some([0x01, 0x20, 0x18]));
        assert!(s25.source.contains("bundled IMSProg.Dat"));

        let mb512 = db
            .chips()
            .iter()
            .find(|c| c.name == "MB85RS512LY")
            .expect("MB85RS512LY");
        assert_eq!(mb512.jedec_id, Some([0x04, 0x7F, 0x46]));
        let mb256 = db
            .chips()
            .iter()
            .find(|c| c.name == "MB85RS256LYA")
            .expect("MB85RS256LYA");
        assert_eq!(mb256.jedec_id, Some([0x04, 0x7F, 0x45]));

        let by25q80 = db
            .chips()
            .iter()
            .filter(|c| strip_voltage_annotation(&c.name) == "BY25Q80AW")
            .collect::<Vec<_>>();
        assert_eq!(by25q80.len(), 1);
        assert_eq!(by25q80[0].voltage, crate::model::Voltage::V3_3);
        assert!(by25q80[0].source.contains("bundled IMSProg.Dat"));

        // Datasheet-confirmed genuine shared IDs stay separate by voltage.
        let fl256 = db
            .chips()
            .iter()
            .find(|c| c.name == "S25FL256S")
            .expect("S25FL256S");
        assert_eq!(fl256.voltage, crate::model::Voltage::V3_3);
        assert_eq!(fl256.jedec_id, Some([0x01, 0x02, 0x19]));

        // Altera EPCS128/EPCQ128/EPCQ128A are 128 Mbit (16 MiB) per their
        // datasheets; the public minipro table carried 8 MiB.
        let alts = db.search("EPCS128", Some(ChipFamily::SpiNor));
        assert_eq!(alts.len(), 1, "EPCS128 should merge into the EF3018 group");
        assert_eq!(alts[0].size_bytes, 16 * 1024 * 1024);
        assert_eq!(alts[0].jedec_id, Some([0xEF, 0x30, 0x18]));
        assert!(alts[0].aliases().contains(&"EPCQ128A"));

        // PMC/PFLASH PM25LQ512B shares JEDEC 7F9D20 with Pm25LD512(C) and
        // uses 32 KiB D8 erase blocks, not the 64 KiB default in legacy tables.
        let pm25 = db
            .by_jedec([0x7F, 0x9D, 0x20])
            .into_iter()
            .find(|c| c.family == ChipFamily::SpiNor && c.name.eq_ignore_ascii_case("Pm25LQ512B"))
            .expect("Pm25LQ512B");
        assert_eq!(pm25.size_bytes, 65536);
        match &pm25.geometry {
            ChipGeometry::SpiNor {
                erase_map,
                erase_ops,
                chip_erase,
                ..
            } => {
                assert_eq!(
                    erase_map.bands(),
                    &[crate::model::EraseBand {
                        start: 0,
                        unit_size: 32768,
                        count: 2
                    }]
                );
                assert_eq!(
                    erase_ops.as_slice(),
                    &[EraseOp {
                        size: 32768,
                        opcode: 0xD8
                    }]
                );
                assert!(chip_erase);
            }
            other => panic!("unexpected Pm25LQ512B geometry: {other:?}"),
        }

        // Eon EN25D16 shares 1C3015 with EN25Q16; ESMT F25L004A shares
        // 8C2013 with the public F25L04P entry.
        let en25 = db.search("EN25D16", Some(ChipFamily::SpiNor));
        assert_eq!(en25.len(), 1);
        assert_eq!(en25[0].jedec_id, Some([0x1C, 0x30, 0x15]));
        let f25 = db.search("F25L004A", Some(ChipFamily::SpiNor));
        assert_eq!(f25.len(), 1);
        assert_eq!(f25[0].jedec_id, Some([0x8C, 0x20, 0x13]));

        // Alias labels are core model codes only; source manufacturer spelling
        // must not leak into candidate names (e.g. XTX TECHNOLOGYLIMITED).
        let xtx = db
            .chips()
            .iter()
            .find(|c| c.name == "XT25W04D")
            .expect("XT25W04D");
        assert_eq!(xtx.aliases(), vec!["XT25Q04A"]);
        let company_terms = [
            "TECHNOLOGY",
            "SEMICONDUCTOR",
            "MICROELECTRONICS",
            "CORPORATION",
            "ELECTRONICS",
            "LIMITED",
            "INCORPORATED",
        ];
        let has_company_text = |value: &str| {
            let upper = value.to_ascii_uppercase();
            company_terms.iter().any(|term| upper.contains(term))
        };
        for chip in db.chips() {
            assert!(
                !has_company_text(&chip.manufacturer),
                "manufacturer {:?} of {} is a full company name",
                chip.manufacturer,
                chip.name
            );
            assert!(
                !has_company_text(&chip.name),
                "chip name {:?} contains manufacturer text",
                chip.name
            );
            for alias in chip.aliases() {
                assert!(
                    !has_company_text(alias),
                    "alias {alias:?} of {} contains manufacturer text",
                    chip.name
                );
            }
        }
    }

    #[test]
    fn search_and_jedec() {
        let db = ChipDatabase::bundled().unwrap();
        let w25q = db.search("W25Q", Some(ChipFamily::SpiNor));
        assert!(!w25q.is_empty());
        let padded = db.search("  w25q  ", Some(ChipFamily::SpiNor));
        assert_eq!(
            padded.iter().map(|c| c.id).collect::<Vec<_>>(),
            w25q.iter().map(|c| c.id).collect::<Vec<_>>(),
            "query whitespace/case must not change matches"
        );
        assert!(
            db.search("  w25q  ", Some(ChipFamily::I2cEeprom))
                .is_empty()
        );
        let hit = db
            .chips()
            .iter()
            .find_map(|c| c.jedec_id.map(|id| (c, id)))
            .expect("at least one JEDEC id");
        assert!(db.by_jedec(hit.1).iter().any(|c| c.id == hit.0.id));
    }

    #[test]
    fn new_eeprom_dataflash_and_swd_families_are_supported() {
        let db = ChipDatabase::bundled().unwrap();
        let find = |name: &str, family: ChipFamily| {
            db.chips()
                .iter()
                .find(|c| c.name == name && c.family == family)
                .unwrap_or_else(|| panic!("missing {family:?} {name}"))
        };

        let at25f = find("AT25F512", ChipFamily::SpiEeprom25);
        assert!(at25f.writable && at25f.is_supported());
        assert!(matches!(
            at25f.geometry,
            ChipGeometry::SpiEeprom25 {
                page_size: 128,
                address_bytes: 3,
                a8_command: false,
                chip_erase: true
            }
        ));

        let eeprom = find("25AA256", ChipFamily::SpiEeprom25);
        assert!(eeprom.writable);
        assert!(matches!(
            eeprom.geometry,
            ChipGeometry::SpiEeprom25 {
                page_size: 64,
                address_bytes: 2,
                ..
            }
        ));

        let m95 = find("M95010", ChipFamily::SpiEeprom95);
        assert!(m95.writable);
        assert!(matches!(
            m95.geometry,
            ChipGeometry::SpiEeprom95 {
                page_size: 16,
                address_bytes: 1,
                a8_command: false
            }
        ));
        let m95m01 = find("M95M01", ChipFamily::SpiEeprom95);
        assert!(matches!(
            m95m01.geometry,
            ChipGeometry::SpiEeprom95 {
                page_size: 256,
                address_bytes: 3,
                ..
            }
        ));

        let df = find("AT45DB161", ChipFamily::DataFlash45);
        assert!(df.writable);
        assert_eq!(df.size_bytes, 2162688);
        assert!(matches!(
            df.geometry,
            ChipGeometry::DataFlash45 {
                page_size: 528,
                page_address_bits: 12,
                full_erase: false
            }
        ));
        let df_overlay = find("AT45DB011D", ChipFamily::DataFlash45);
        assert_eq!(df_overlay.size_bytes, 135168);
        assert!(matches!(
            df_overlay.geometry,
            ChipGeometry::DataFlash45 { page_size: 264, .. }
        ));

        let swd = find("STM32F103C8", ChipFamily::SwdArm);
        assert!(swd.writable && swd.is_supported());
        assert_eq!(swd.size_bytes, 65536);
        assert!(matches!(
            swd.geometry,
            ChipGeometry::SwdArm { page_size: 1024 }
        ));
        assert_eq!(
            parse_imported("公开芯片资料\tSpiEeprom95\tST\tM95020\t256\t3.3\t-\t1\tspieeprom95\tpage=16,addr_bytes=1,a8=0\t公开来源: test https://example.com".as_bytes())
                .unwrap()[0]
                .geometry,
            ChipGeometry::SpiEeprom95 {
                page_size: 16,
                address_bytes: 1,
                a8_command: false
            }
        );
    }

    #[test]
    fn malformed_database_rejected() {
        assert!(ChipDatabase::parse(&[0u8; 10], "bad").is_err());
    }

    #[test]
    fn public_erase_geometry_overrides_generic_legacy_64k_default() {
        let db = ChipDatabase::bundled().unwrap();
        let cases = [
            // name, jedec, size, unit, opcode, chip_erase
            ("Pm25LQ512B", [0x7F, 0x9D, 0x20], 65536, 32768, 0xD8, true),
            ("Pm25LQ010B", [0x7F, 0x9D, 0x21], 131072, 32768, 0xD8, true),
            ("Pm25LV010", [0x7F, 0x9D, 0x7C], 131072, 32768, 0xD8, true),
            ("M25P128", [0x20, 0x20, 0x18], 16777216, 262144, 0xD8, true),
            ("GD25D05C", [0xC8, 0x40, 0x10], 65536, 32768, 0x52, true),
            ("MX25L512E", [0xC2, 0x20, 0x10], 65536, 65536, 0x52, true),
            ("AT25F512B", [0x1F, 0x65, 0x00], 65536, 32768, 0x52, true),
            (
                "MX25L25635F",
                [0xC2, 0x20, 0x19],
                33554432,
                65536,
                0xDC,
                true,
            ),
            ("W25Q256FV", [0xEF, 0x40, 0x19], 33554432, 65536, 0xD8, true),
            ("W25X05", [0xEF, 0x30, 0x10], 65536, 65536, 0xD8, false),
        ];

        for (name, jedec, size, unit, opcode, chip_erase) in cases {
            let chip = db
                .search(name, Some(ChipFamily::SpiNor))
                .into_iter()
                .find(|c| c.jedec_id == Some(jedec) && c.size_bytes == size)
                .unwrap_or_else(|| panic!("{name} {jedec:02X?} {size} not found"));
            match &chip.geometry {
                ChipGeometry::SpiNor {
                    erase_map,
                    erase_ops,
                    chip_erase: has_chip_erase,
                    ..
                } => {
                    assert_eq!(
                        erase_map.bands(),
                        &[crate::model::EraseBand {
                            start: 0,
                            unit_size: unit,
                            count: size / unit,
                        }],
                        "{name} erase map"
                    );
                    assert_eq!(
                        erase_ops.as_slice(),
                        &[EraseOp { size: unit, opcode }],
                        "{name} erase ops"
                    );
                    assert_eq!(*has_chip_erase, chip_erase, "{name} chip_erase");
                }
                other => panic!("{name}: unexpected geometry {other:?}"),
            }
        }
    }

    #[test]
    fn public_overlay_preserves_graded_boot_block_layouts() {
        let db = ChipDatabase::bundled().unwrap();
        let chip = db
            .search("EN25B10T", Some(ChipFamily::SpiNor))
            .into_iter()
            .find(|c| c.jedec_id == Some([0x1C, 0x20, 0x11]) && c.size_bytes == 131072)
            .expect("EN25B10T");
        match &chip.geometry {
            ChipGeometry::SpiNor {
                erase_map,
                erase_ops,
                chip_erase,
                ..
            } => {
                assert_eq!(
                    erase_map.bands(),
                    &[
                        crate::model::EraseBand {
                            start: 0,
                            unit_size: 32768,
                            count: 3,
                        },
                        crate::model::EraseBand {
                            start: 98304,
                            unit_size: 16384,
                            count: 1,
                        },
                        crate::model::EraseBand {
                            start: 114688,
                            unit_size: 8192,
                            count: 1,
                        },
                        crate::model::EraseBand {
                            start: 122880,
                            unit_size: 4096,
                            count: 2,
                        },
                    ]
                );
                assert_eq!(erase_ops.len(), 4);
                assert!(erase_ops.iter().all(|op| op.opcode == 0xD8));
                for size in [4096, 8192, 16384, 32768] {
                    assert!(erase_ops.iter().any(|op| op.size == size));
                }
                assert!(*chip_erase);
            }
            other => panic!("unexpected EN25B10T geometry: {other:?}"),
        }
    }

    #[test]
    fn every_writable_spi_nor_band_has_an_erase_opcode() {
        let db = ChipDatabase::bundled().unwrap();
        let mut checked = 0usize;
        for chip in db.chips() {
            if chip.family != ChipFamily::SpiNor || !chip.writable {
                continue;
            }
            let ChipGeometry::SpiNor {
                erase_map,
                erase_ops,
                ..
            } = &chip.geometry
            else {
                panic!("{}: writable SPI NOR without SPI NOR geometry", chip.name);
            };
            for band in erase_map.bands() {
                assert!(
                    erase_ops
                        .iter()
                        .any(|op| op.size == band.unit_size && op.opcode != 0),
                    "{}: no erase opcode for {} byte units",
                    chip.name,
                    band.unit_size
                );
            }
            for op in erase_ops {
                assert!(
                    op.size != 0 && chip.size_bytes % op.size == 0,
                    "{}: erase op {} bytes does not divide chip size {}",
                    chip.name,
                    op.size,
                    chip.size_bytes
                );
            }
            checked += 1;
        }
        assert!(checked > 900, "expected broad NOR coverage, got {checked}");
    }
}
