#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Build the public chip overlay from GPL-compatible public chip tables.

Inputs (checked out at the commits recorded in tools/chip_db_sources.json):
  minipro/devices.h
  minipro-gitlab/infoic.xml (INFOICT76 section)
  flashrom/flashchips/*.c, flashrom/flashchips.c, flashrom/include/flashchips.h
  SNANDer/src/spi_nand_flash.c
  u-boot/drivers/mtd/spi/spi-nor-ids.c

Every generated record carries at least one "公开来源:" metadata line with a
pinned public URL.  The script never reads proprietary vendor databases.

Usage:
  python -I tools/build_chip_db.py --sources C:/tmp/chipdb-src --out data/chips_imported.tsv
  python -I tools/build_chip_db.py --check data/chips_imported.tsv
"""

from __future__ import annotations

import argparse
import ast
import json
import math
import re
import sys
from collections import Counter, defaultdict
from dataclasses import dataclass, field
from pathlib import Path

SOURCE_LABEL = "公开芯片资料"
MIN_RECORDS = 2505
VOLTAGES = {"1.2", "1.8", "2.5", "3.3", "5.0", "unknown"}
BANNED_TERMS = ("neoprogrammer", "xtw5", "chiplist.dat", "login.dat")


@dataclass
class Record:
    family: str
    manufacturer: str
    name: str
    size: int
    voltage: str
    jedec: str
    writable: int
    kind: str
    args: str
    origins: list[str] = field(default_factory=list)
    notes: list[str] = field(default_factory=list)

    @property
    def metadata(self) -> list[str]:
        return [*self.origins, *self.notes]

    @property
    def identity(self) -> tuple:
        return (
            self.family,
            self.manufacturer.casefold(),
            self.name.casefold(),
            self.size,
            self.voltage,
            self.jedec,
        )


def load_manifest() -> dict:
    path = Path(__file__).with_name("chip_db_sources.json")
    return json.loads(path.read_text(encoding="utf-8"))["sources"]


def provenance(manifest: dict, key: str, relative_file: str | None = None) -> str:
    src = manifest[key]
    rel = relative_file or src["path"]
    blob = "/-/blob/" if "gitlab.com" in src["repo"] else "/blob/"
    url = f"{src['repo']}{blob}{src['commit']}/{rel}"
    return f"公开来源: {key} {rel} ({src['license']}) {url}"


def c_expr_macros(paths: list[Path]) -> dict[str, str]:
    macros: dict[str, str] = {}
    for path in paths:
        for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            m = re.match(r"\s*#define\s+([A-Za-z_][A-Za-z0-9_]*)\s+(.+?)\s*$", line)
            if m:
                macros[m.group(1)] = re.sub(r"/\*.*?\*/", "", m.group(2)).strip()
    return macros


def resolve_c(expr: str | None, macros: dict[str, str]) -> int | None:
    if expr is None:
        return None
    expr = re.sub(r"/\*.*?\*/", "", expr, flags=re.S)
    expr = expr.strip().rstrip(",")
    for _ in range(24):
        changed = False

        def sub(match: re.Match[str]) -> str:
            nonlocal changed
            key = match.group(0)
            if key in macros:
                changed = True
                return f"({macros[key]})"
            if key in {"KiB", "MiB", "GiB"}:
                changed = True
                return str({"KiB": 1024, "MiB": 1024**2, "GiB": 1024**3}[key])
            return key

        expr = re.sub(r"\b[A-Za-z_][A-Za-z0-9_]*\b", sub, expr)
        if not changed:
            break
    try:
        tree = ast.parse(expr, mode="eval")
    except SyntaxError:
        return None
    allowed = (
        ast.Expression,
        ast.BinOp,
        ast.UnaryOp,
        ast.Constant,
        ast.Add,
        ast.Sub,
        ast.Mult,
        ast.Div,
        ast.FloorDiv,
        ast.Mod,
        ast.BitOr,
        ast.BitAnd,
        ast.LShift,
        ast.RShift,
        ast.USub,
        ast.UAdd,
    )
    if not all(isinstance(node, allowed) for node in ast.walk(tree)):
        return None
    try:
        value = eval(compile(tree, "<chip-expr>", "eval"), {"__builtins__": {}}, {})
    except (ArithmeticError, ValueError, TypeError):
        return None
    if isinstance(value, float) and value.is_integer():
        value = int(value)
    return value if isinstance(value, int) else None


def split_chip_names(name: str) -> list[str]:
    """Split genuine alias lists, but keep suffix pairs such as MX25U3235E/F."""
    strip_dots = lambda part: re.sub(r"\.{2,}[A-Za-z0-9]*$", "", part.strip()).strip()
    parts = [strip_dots(part) for part in name.split("/") if part.strip()]
    if len(parts) > 1 and all(len(part) >= 3 and any(ch.isdigit() for ch in part) for part in parts):
        return parts
    return [strip_dots(name)]


def clean_minipro_name(raw: str) -> str:
    name = raw.strip()
    name = re.sub(r"\s*@.*$", "", name)
    name = re.sub(r"\[[^\]]*\]$", "", name)
    name = re.sub(r"\s*#\d+$", "", name)
    # Package/temperature suffixes such as TMC93LC46(x16)(J,W); keep (x8)/(x16).
    while True:
        m = re.search(r"\s*\((?!x(?:8|16)\))[^()]*\)\s*$", name)
        if not m:
            break
        name = name[: m.start()].rstrip()
    return name.strip()


def minipro_entries(path: Path) -> list[dict]:
    text = path.read_text(encoding="utf-8", errors="replace")
    blocks = re.findall(r'\{\s*\.name\s*=\s*"([^"]+)"(.*?)\n\}', text, re.S)
    entries = []
    for raw_name, body in blocks:
        values: dict[str, int | None] = {"raw_name": raw_name}
        for key in (
            "protocol_id",
            "variant",
            "chip_id",
            "chip_id_bytes_count",
            "code_memory_size",
            "write_buffer_size",
        ):
            m = re.search(r"\.%s\s*=\s*([^,\n]+)" % key, body)
            values[key] = int(m.group(1).strip(), 0) if m else None
        entries.append(values)
    return entries


def manufacturer_from_name(name: str, rules: list[tuple[str, str]]) -> str:
    upper = name.upper()
    for pattern, manufacturer in rules:
        if re.match(pattern, upper):
            return manufacturer
    prefix = re.match(r"^[A-Za-z]+", upper)
    return prefix.group(0) if prefix else "GENERIC"


I2C_MANUFACTURERS = [
    (r"^AT24", "ATMEL"),
    (r"^24(?:AA|LC|FC)", "MICROCHIP"),
    (r"^M24", "ST"),
    (r"^ST24", "ST"),
    (r"^CAT24", "ONSEMI"),
    (r"^FM24", "FUDAN"),
    (r"^BR24", "ROHM"),
    (r"^SST24", "SST"),
    (r"^PCF85", "NXP"),
    (r"^24C", "GENERIC"),
]

MW_MANUFACTURERS = [
    (r"^93(?:AA|LC)", "MICROCHIP"),
    (r"^AT93", "ATMEL"),
    (r"^BR93", "ROHM"),
    (r"^CAT93", "ONSEMI"),
    (r"^FM93", "FUDAN"),
    (r"^ST93", "ST"),
    (r"^TMC93", "TMC"),
    (r"^93", "GENERIC"),
]


SWD_ARM_PUBLIC = [
    ("ST", "STM32F030F4", 16384, 1024, "https://www.st.com/resource/en/datasheet/stm32f030f4.pdf"),
    ("ST", "STM32F103C8", 65536, 1024, "https://www.st.com/resource/en/datasheet/stm32f103c8.pdf"),
    ("ST", "STM32F103RB", 131072, 1024, "https://www.st.com/resource/en/datasheet/stm32f103rb.pdf"),
    ("ST", "STM32F103RC", 262144, 2048, "https://www.st.com/resource/en/datasheet/stm32f103rc.pdf"),
    ("ST", "STM32F103ZE", 524288, 2048, "https://www.st.com/resource/en/datasheet/stm32f103ze.pdf"),
]


def minipro_eeprom25_geometry(name: str, size: int) -> tuple[int, int, int, int]:
    upper = name.upper()
    if upper.startswith("AT25F"):
        return (128 if size == 65536 else 256), 3, 0, 1
    if size <= 256:
        page, addr_bytes, a8, chip_erase = 16, 1, 0, 0
    elif size == 512:
        page, addr_bytes, a8, chip_erase = 16, 1, 1, 0
    elif size <= 8192:
        page, addr_bytes, a8, chip_erase = 32, 2, 0, 0
    elif size <= 32768:
        page, addr_bytes, a8, chip_erase = 64, 2, 0, 0
    elif size == 65536:
        page, addr_bytes, a8, chip_erase = 128, 2, 0, 1
    else:
        page, addr_bytes, a8, chip_erase = 256, 3, 0, 0
    if upper.startswith(("25AA512", "25LC512")):
        chip_erase = 1
    return page, addr_bytes, a8, chip_erase


def dataflash45_geometry(name: str, size: int) -> tuple[int, int] | None:
    m = re.match(r"AT45DB(\d{3})", name.upper())
    if not m:
        return None
    code = int(m.group(1))
    page, main = (264, 256) if code <= 81 else (528, 512)
    if size % page == 0 and size // page in (512, 1024, 2048, 4096, 8192, 16384):
        pages = size // page
    else:
        if size % main != 0:
            return None
        pages = size // main
    if pages <= 0:
        return None
    return pages * page, page


def records_from_minipro(
    sources_dir: Path, manifest: dict
) -> tuple[list[Record], Counter]:
    path = sources_dir / "minipro" / manifest["minipro"]["path"]
    entries = minipro_entries(path)
    origin = provenance(manifest, "minipro")
    counts: Counter[str] = Counter()
    records: list[Record] = []

    # I2C EEPROM (minipro protocol 0x01).
    by_name: dict[str, list[tuple[int, int]]] = defaultdict(list)
    for row in entries:
        if row["protocol_id"] != 0x01:
            continue
        name = clean_minipro_name(row["raw_name"])
        size = row["code_memory_size"]
        page = row["write_buffer_size"]
        if not name or not size or not page or page > 256:
            counts["i2c-invalid"] += 1
            continue
        by_name[name].append((size, page))
    for name, variants in sorted(by_name.items()):
        counts_rows = Counter(variants)
        (size, page), _ = counts_rows.most_common(1)[0]
        addr_bytes = 1 if size <= 0x800 else 2
        mask = size // 0x100 - 1 if addr_bytes == 1 and size in (0x200, 0x400, 0x800) else 0
        upper = name.upper()
        high = "c1025" if "1025" in upper else ("c515" if re.search(r"(?:^|\D)515(?:\D|$)", upper) else "none")
        records.append(
            Record(
                family="I2cEeprom",
                manufacturer=manufacturer_from_name(name, I2C_MANUFACTURERS),
                name=name,
                size=size,
                voltage="3.3",
                jedec="-",
                writable=1,
                kind="i2c",
                args=f"addr_bytes={addr_bytes},page={page},mask={mask},high={high}",
                origins=[origin],
            )
        )
        counts["i2c"] += 1

    # Microwire EEPROM (minipro protocol 0x02).
    mw_seen: set[tuple] = set()
    for row in entries:
        if row["protocol_id"] != 0x02:
            continue
        name = clean_minipro_name(row["raw_name"])
        size = row["code_memory_size"]
        variant = row["variant"] or 0
        if not name or not size:
            counts["mw-invalid"] += 1
            continue
        m = re.search(r"\(x(8|16)\)", name)
        if m:
            org = int(m.group(1))
        else:
            org = 16 if (variant & 0x80) else 8
            name = f"{name}(x{org})"
        words = size * 8 // org
        if words <= 0 or (words & (words - 1)) != 0:
            counts["mw-invalid-words"] += 1
            continue
        addr_bits = words.bit_length() - 1
        if not 4 <= addr_bits <= 16:
            counts["mw-invalid-addr"] += 1
            continue
        key = (name.casefold(), size, org, addr_bits)
        if key in mw_seen:
            continue
        mw_seen.add(key)
        records.append(
            Record(
                family="Microwire",
                manufacturer=manufacturer_from_name(name, MW_MANUFACTURERS),
                name=name,
                size=size,
                voltage="5.0",
                jedec="-",
                writable=1,
                kind="mw",
                args=f"org={org},addr={addr_bits}",
                origins=[origin],
            )
        )
        counts["mw"] += 1

    # 25-series / 95-series SPI EEPROM (minipro protocol 0x03).
    eeprom_seen: set[tuple[str, str]] = set()
    for row in entries:
        if row["protocol_id"] != 0x03:
            continue
        name = clean_minipro_name(row["raw_name"])
        size = row["code_memory_size"] or 0
        upper = name.upper()
        if not name or size <= 0:
            continue
        is_95 = bool(re.match(r"^(?:M95|BR95)", upper))
        is_25 = bool(re.match(r"^(?:25(?:AA|LC|C)|AT25|ST25)", upper))
        if not is_95 and not is_25:
            continue
        # 25 EEPROM uses the dedicated protocol ID with no JEDEC chip_id.
        if is_25 and (row["chip_id"] or 0) != 0:
            continue
        family = "SpiEeprom95" if is_95 else "SpiEeprom25"
        key = (family, name.casefold())
        if key in eeprom_seen:
            continue
        eeprom_seen.add(key)
        if is_95:
            if size <= 256:
                page, addr_bytes, a8 = 16, 1, 0
            elif size == 512:
                page, addr_bytes, a8 = 16, 1, 1
            elif size <= 8192:
                page, addr_bytes, a8 = 32, 2, 0
            elif size <= 32768:
                page, addr_bytes, a8 = 64, 2, 0
            elif size <= 65536:
                page, addr_bytes, a8 = 128, 2, 0
            else:
                page, addr_bytes, a8 = 256, 3, 0
            args = f"page={page},addr_bytes={addr_bytes},a8={a8}"
            kind = "spieeprom95"
        else:
            page, addr_bytes, a8, chip_erase = minipro_eeprom25_geometry(name, size)
            args = (
                f"page={page},addr_bytes={addr_bytes},a8={a8},"
                f"chip_erase={chip_erase}"
            )
            kind = "spieeprom25"
        records.append(
            Record(
                family=family,
                manufacturer=manufacturer_from_name(name, I2C_MANUFACTURERS),
                name=name,
                size=size,
                voltage="3.3",
                jedec="-",
                writable=1,
                kind=kind,
                args=args,
                origins=[origin],
            )
        )
        counts[family.lower()] += 1

    # DataFlash 45xx (minipro protocol 0x04).
    df_seen: set[str] = set()
    for row in entries:
        if row["protocol_id"] != 0x04:
            continue
        name = clean_minipro_name(row["raw_name"])
        size = row["code_memory_size"] or 0
        if not name or size <= 0 or not name.upper().startswith("AT45"):
            continue
        if name.casefold() in df_seen:
            continue
        df_seen.add(name.casefold())
        geometry = dataflash45_geometry(name, size)
        if geometry is None:
            counts["dataflash45-invalid"] += 1
            continue
        total, page = geometry
        records.append(
            Record(
                family="DataFlash45",
                manufacturer=manufacturer_from_name(name, MW_MANUFACTURERS),
                name=name,
                size=total,
                voltage="3.3",
                jedec="-",
                writable=1,
                kind="dataflash45",
                args=f"page={page},full_erase=0",
                origins=[origin],
            )
        )
        counts["dataflash45"] += 1

    # Public SWD ARM targets.  These rows describe the target flash geometry
    # only; the target-specific SWD programming algorithm stays in firmware.
    for manuf, name, size, page, url in SWD_ARM_PUBLIC:
        records.append(
            Record(
                family="SwdArm",
                manufacturer=manuf,
                name=name,
                size=size,
                voltage="3.3",
                jedec="-",
                writable=1,
                kind="swd",
                args=f"page={page}",
                origins=[f"公开来源: ST datasheet {url}"],
            )
        )
        counts["swd"] += 1

    # Other minipro families are kept as clearly-labelled unsupported entries so
    # the database still covers parts the current protocol engine does not drive.
    unsupported_specs = (
        (0x71, "Avr", lambda name, size, row: True, "AVR ISP/high-voltage programming is not implemented"),
        (0x73, "Avr", lambda name, size, row: True, "AVR ISP/high-voltage programming is not implemented"),
    )
    for protocol, family, predicate, reason in unsupported_specs:
        seen: set[str] = set()
        for row in entries:
            if row["protocol_id"] != protocol:
                continue
            name = clean_minipro_name(row["raw_name"])
            size = row["code_memory_size"] or 0
            if not name or name.casefold() in seen or not predicate(name, size, row):
                continue
            seen.add(name.casefold())
            manufacturer = manufacturer_from_name(name, MW_MANUFACTURERS if family == "Avr" else [])
            if family == "Avr":
                manufacturer = "ATMEL" if re.match(r"^(?:AT|ATtiny|ATmega|AT90)", name.upper()) else "GENERIC"
            records.append(
                Record(
                    family=family,
                    manufacturer=manufacturer,
                    name=name,
                    size=size,
                    voltage="5.0",
                    jedec="-",
                    writable=0,
                    kind="unsupported",
                    args=reason,
                    origins=[origin],
                )
            )
            counts[f"{family.lower()}-unsupported"] += 1
    return records, counts


def flashrom_vendor(vendor: str) -> str:
    mapping = {
        "Winbond": "WINBOND",
        "GigaDevice": "GIGADEVICE",
        "Macronix": "MACRONIX",
        "Micron/Numonyx/ST": "MICRON",
        "Micron": "MICRON",
        "Spansion": "SPANSION",
        "XMC": "XMC",
        "Puya": "PUYA",
        "Boya": "BOYA",
        "Boya Microelectronics": "BOYA",
        "Boya/BoHong Microelectronics": "BOYA",
        "Fudan Microelectronics": "FUDAN",
        "Fudan": "FUDAN",
        "Eon": "EON",
        "ESMT": "ESMT",
        "SST": "SST",
        "Atmel": "ATMEL",
        "ST": "ST",
        "AMIC": "AMIC",
        "ISSI": "ISSI",
        "FIDELIX": "FIDELIX",
        "Fidelix": "FIDELIX",
        "Giantec": "GIGANTEC",
        "ZettaDevice": "ZETTA",
        "Zetta Device": "ZETTA",
        "XTX": "XTX",
        "XTX Technology Limited": "XTX",
        "Zbit": "ZBIT",
        "Zbit Semiconductor, Inc.": "ZBIT",
    }
    return mapping.get(vendor, re.sub(r"[^A-Z0-9]+", "", vendor.upper()) or "GENERIC")


def flashrom_voltage(expr: str, macros: dict[str, str]) -> str | None:
    values: list[int] = []
    for token in re.findall(r"[A-Za-z_][A-Za-z0-9_]*|\d+", expr):
        if token.isdigit():
            values.append(int(token))
        else:
            value = resolve_c(token, macros)
            if value is not None:
                values.append(value)
    if not values:
        return None
    lo, hi = min(values), max(values)
    if hi <= 1500:
        return "1.2"
    if hi <= 2000:
        return "1.8"
    if hi <= 2600:
        return "2.5"
    if lo >= 4000:
        return "5.0"
    return "3.3"


def parse_flashrom_erasers(
    chunk: str, total: int, macros: dict[str, str]
) -> tuple[list[tuple[list[tuple[int, int]], int]], bool]:
    """Return (eraser_layouts, chip_erase).

    Each layout is ``(pairs, opcode)`` where pairs are the ``(size, count)``
    regions in address order and must sum to ``total``. A single pair is a
    uniform block eraser; several pairs describe parts with graded blocks
    (for example EON EN25B10's 4/8/16/32 KiB boot-block layout) or 256 KiB
    blocks. Whole-chip-only entries (count == 1 and size == total) become the
    chip_erase flag instead of a block layout.
    """
    layouts: list[tuple[list[tuple[int, int]], int]] = []
    chip_erase = False
    if "SPI_ERASERS_20_52_D8_60_C7" in chunk:
        for block, opcode in ((4096, 0x20), (32768, 0x52), (65536, 0xD8)):
            if total % block == 0:
                layouts.append(([(block, total // block)], opcode))
        chip_erase = True
    for m in re.finditer(r"\.eraseblocks\s*=\s*\{", chunk):
        start = m.end() - 1
        depth = 0
        end = start
        while end < len(chunk):
            if chunk[end] == "{":
                depth += 1
            elif chunk[end] == "}":
                depth -= 1
                if depth == 0:
                    break
            end += 1
        block_text = chunk[start : end + 1]
        tail = chunk[end + 1 : end + 500]
        em = re.search(r"\.block_erase\s*=\s*SPI_BLOCK_ERASE_([0-9A-Fa-f]+)", tail)
        if not em:
            continue
        opcode = int(em.group(1), 16)
        pairs: list[tuple[int, int]] = []
        valid = True
        for pm in re.finditer(r"\{\s*([^{},]+?)\s*,\s*([^{},]+?)\s*\}", block_text):
            size = resolve_c(pm.group(1), macros)
            count = resolve_c(pm.group(2), macros)
            if size is None or count is None or size <= 0 or count <= 0:
                valid = False
                break
            pairs.append((size, count))
        if not valid or not pairs:
            continue
        if sum(size * count for size, count in pairs) != total:
            continue
        if (
            len(pairs) == 1
            and pairs[0][1] == 1
            and pairs[0][0] == total
            and opcode in (0xC7, 0x60, 0x62)
        ):
            chip_erase = True
            continue
        if any(size < 4096 or (size & (size - 1)) != 0 for size, _ in pairs):
            continue
        layouts.append((pairs, opcode))
    return layouts, chip_erase


def flashrom_jedec_id(manufacture_id: int, model_id: int) -> str | None:
    """Encode flashrom's RDID fields as the 3-byte ID read by 0x9F.

    Most parts use one manufacturer byte plus a two-byte model ID. Parts with
    a JEDEC continuation prefix store a two-byte manufacturer ID (for example
    PMC_ID = 0x7F9D); when the model ID is one byte the combined 3-byte ID is
    7F 9D 20, not 9D 00 20. Four-byte RDID tables cannot be represented here.
    """
    if manufacture_id in (0xFFFE, 0xFFFF) or model_id in (0xFFFE, 0xFFFF):
        return None
    if manufacture_id <= 0xFF:
        if model_id > 0xFFFF:
            return None
        return f"{manufacture_id:02X}{model_id:04X}"
    if manufacture_id > 0xFFFF or model_id > 0xFF:
        return None
    return f"{manufacture_id:04X}{model_id:02X}"


def records_from_flashrom(
    sources_dir: Path, manifest: dict
) -> tuple[list[Record], Counter]:
    root = sources_dir / "flashrom"
    macros = c_expr_macros(
        [root / "flashchips.c", root / "include" / "flashchips.h"]
    )
    # Numeric-only ID macros; ignores comments and non-literal metadata.
    for line in (root / "include" / "flashchips.h").read_text(
        encoding="utf-8", errors="replace"
    ).splitlines():
        m = re.match(r"\s*#define\s+([A-Za-z_][A-Za-z0-9_]*)\s+(0x[0-9A-Fa-f]+|\d+)\b", line)
        if m:
            macros[m.group(1)] = m.group(2)
    # Size macros in flashchips.c are KiB unless an explicit unit is given.
    for line in (root / "flashchips.c").read_text(
        encoding="utf-8", errors="replace"
    ).splitlines():
        m = re.match(r"#define\s+(SIZE_[A-Za-z0-9]+)\s+(.+)$", line)
        if m:
            macros[m.group(1)] = re.sub(r"//.*", "", m.group(2)).strip()

    records: list[Record] = []
    counts: Counter[str] = Counter()
    for path in sorted((root / "flashchips").glob("*.c")):
        text = path.read_text(encoding="utf-8", errors="replace")
        if "GPL-2.0-or-later" not in text:
            counts["skipped-non-gpl2+"] += 1
            continue
        origin = provenance(manifest, "flashrom", f"flashchips/{path.name}")
        for chunk in re.split(r"(?m)^\t\{\r?\n", text)[1:]:
            if ".vendor" not in chunk or ".name" not in chunk:
                continue

            def fstr(field: str) -> str | None:
                m = re.search(r'\.%s\s*=\s*"([^"]+)"' % field, chunk)
                return m.group(1).strip() if m else None

            vendor = fstr("vendor")
            name = fstr("name")
            bust = re.search(r"\.bustype\s*=\s*(\w+)", chunk)
            probe = re.search(r"\.probe\s*=\s*(\w+)", chunk)
            if (
                not vendor
                or not name
                or not bust
                or bust.group(1) != "BUS_SPI"
                or not probe
                or probe.group(1) != "PROBE_SPI_RDID"
            ):
                continue
            if vendor.lower() == "unknown":
                counts["skipped-unknown"] += 1
                continue

            def fint(field: str) -> int | None:
                m = re.search(r"\.%s\s*=\s*([^,\n]+)" % field, chunk)
                return resolve_c(m.group(1), macros) if m else None

            total_kib = fint("total_size")
            page = fint("page_size")
            manufacture_id = fint("manufacture_id")
            model_id = fint("model_id")
            if None in (total_kib, page, manufacture_id, model_id):
                counts["unresolved"] += 1
                continue
            assert total_kib is not None and page is not None
            assert manufacture_id is not None and model_id is not None
            jedec = flashrom_jedec_id(manufacture_id, model_id)
            if jedec is None:
                counts["skipped-wide-jedec"] += 1
                continue
            total = total_kib * 1024
            if total <= 0 or page <= 0:
                counts["invalid-size"] += 1
                continue
            vm = re.search(r"\.voltage\s*=\s*\{([^}]+)\}", chunk)
            voltage = flashrom_voltage(vm.group(1), macros) if vm else None
            if voltage is None:
                counts["missing-voltage"] += 1
                continue
            layouts, chip_erase = parse_flashrom_erasers(chunk, total, macros)
            if not layouts:
                counts["no-eraser"] += 1
                continue
            uniform = [
                (pairs[0][0], opcode) for pairs, opcode in layouts if len(pairs) == 1
            ]
            geometry: str | None = None
            if uniform:
                block = max(size for size, _ in uniform)
                if block < 4096 or total % block != 0:
                    counts["unsupported-block"] += 1
                    continue
                opcode = next(op for size, op in uniform if size == block)
                geometry = f"block={block},op={opcode}"
            else:
                pairs, opcode = layouts[0]
                start = 0
                band_parts: list[str] = []
                op_parts: list[str] = []
                seen_ops: set[tuple[int, int]] = set()
                for size, count in pairs:
                    if size < 4096 or (size & (size - 1)) != 0 or total % size != 0:
                        counts["unsupported-block"] += 1
                        break
                    band_parts.append(f"{start}:{size}:{count}")
                    if (size, opcode) not in seen_ops:
                        op_parts.append(f"{size}:{opcode}")
                        seen_ops.add((size, opcode))
                    start += size * count
                else:
                    if start != total:
                        counts["unsupported-block"] += 1
                        continue
                    geometry = (
                        f"bands={';'.join(band_parts)},ops={';'.join(op_parts)}"
                    )
            if geometry is None:
                continue
            mfr = manufacture_id & 0xFF
            if total > 16 * 1024 * 1024:
                lowered = vendor.lower()
                if mfr == 0xEF or "winbond" in lowered:
                    addr = "4winbond"
                elif mfr == 0x01 or "spansion" in lowered:
                    addr = "4spansion"
                else:
                    addr = "4std"
            else:
                addr = "3byte"
            for alias in split_chip_names(name):
                records.append(
                    Record(
                        family="SpiNor",
                        manufacturer=flashrom_vendor(vendor),
                        name=alias,
                        size=total,
                        voltage=voltage,
                        jedec=jedec,
                        writable=1,
                        kind="nor",
                        args=(
                            f"page={page},addr={addr},{geometry},"
                            f"chip_erase={1 if chip_erase else 0}"
                        ),
                        origins=[origin],
                    )
                )
                counts["nor"] += 1
    return records, counts


def flashrom_vendor_ids(sources_dir: Path) -> dict[int, str]:
    path = sources_dir / "flashrom" / "include" / "flashchips.h"
    vendor_map: dict[int, str] = {}
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        m = re.match(
            r"\s*#define\s+([A-Z0-9_]+?)(?:_NEX)?_ID(?:_NOPREFIX)?\s+(0x[0-9A-Fa-f]+|\d+)\b",
            line,
        )
        if not m:
            continue
        name = m.group(1).replace("_", "")
        vendor_map.setdefault(int(m.group(2), 0) & 0xFF, name)
    return vendor_map


def records_from_uboot(
    sources_dir: Path, manifest: dict
) -> tuple[list[Record], Counter]:
    path = sources_dir / "u-boot" / manifest["u-boot"]["path"]
    text = path.read_text(encoding="utf-8", errors="replace")
    if "SPDX-License-Identifier: GPL-2.0+" not in text[:200]:
        raise RuntimeError("U-Boot spi-nor-ids.c is no longer GPL-2.0+")
    origin = provenance(manifest, "u-boot")
    vendor_ids = flashrom_vendor_ids(sources_dir)
    records: list[Record] = []
    counts: Counter[str] = Counter()
    pattern = re.compile(
        r"\bINFO\s*\(\s*\"([^\"]+)\"\s*,\s*(0x[0-9A-Fa-f]+|\d+)\s*,\s*"
        r"(0x[0-9A-Fa-f]+|\d+)\s*,\s*([^,]+?)\s*,\s*([^,]+?)\s*,\s*([^)]+?)\s*\)",
        re.S,
    )
    for m in pattern.finditer(text):
        name, jedec_text, ext_text, sector_text, nsec_text, flags = m.groups()
        jedec = int(jedec_text, 0)
        ext = int(ext_text, 0)
        if ext != 0 or jedec <= 0 or jedec > 0xFFFFFF:
            counts["wide-id"] += 1
            continue
        sector = resolve_c(sector_text, {})
        n_sectors = resolve_c(nsec_text, {})
        if not sector or not n_sectors:
            counts["unresolved"] += 1
            continue
        total = sector * n_sectors
        if total <= 0 or total > 1024**3:
            counts["unsupported-size"] += 1
            continue
        upper_name = name.upper()
        if upper_name.startswith("AT45"):
            counts["dataflash-skipped"] += 1
            continue
        mfr = (jedec >> 16) & 0xFF
        model = jedec & 0xFFFF
        if total >= 65536 and total % 65536 == 0:
            block = 65536
        elif total >= 4096 and total % 4096 == 0 and "SECT_4K" in flags:
            block = 4096
        else:
            counts["unsupported-block"] += 1
            continue
        opcode = 0xD8 if block == 65536 else 0x20
        addr = "3byte"
        if total > 16 * 1024 * 1024:
            manufacturer_hint = vendor_ids.get(mfr, "")
            if mfr == 0xEF or "WINBOND" in manufacturer_hint:
                addr = "4winbond"
            elif mfr == 0x01 or "SPANSION" in manufacturer_hint:
                addr = "4spansion"
            else:
                addr = "4std"
        records.append(
            Record(
                family="SpiNor",
                manufacturer=vendor_ids.get(mfr, f"JEDEC_{mfr:02X}"),
                name=upper_name,
                size=total,
                voltage="3.3",
                jedec=f"{mfr:02X}{model:04X}",
                writable=1,
                kind="nor",
                args=f"page=256,addr={addr},block={block},op={opcode},chip_erase=1",
                origins=[origin],
                notes=["备注: U-Boot 表未给出电压范围，按 3.3 V 归类"],
            )
        )
        counts["nor"] += 1
    return records, counts


XML_VOLTAGE_CODES = {
    0x00: "5.0",
    0x01: "3.3",
    0x02: "3.3",
    0x06: "1.8",
    0x08: "3.3",  # 3.0 V XGecu code, grouped with 3.3 V parts
    0x09: "1.2",
}

NOR_MANUFACTURERS = [
    (r"^W25", "WINBOND"),
    (r"^GD", "GIGADEVICE"),
    (r"^MX", "MACRONIX"),
    (r"^XM", "XMC"),
    (r"^EN", "EON"),
    (r"^S25", "SPANSION"),
    (r"^AT25|^AT26", "ATMEL"),
    (r"^FM25", "FUDAN"),
    (r"^BY25", "BOYA"),
    (r"^P25|^PY25", "PUYA"),
    (r"^ZB25", "ZBIT"),
    (r"^XT25", "XTX"),
    (r"^IS25", "ISSI"),
    (r"^MT25|^MT35", "MICRON"),
    (r"^N25Q", "MICRON"),
    (r"^LE25", "SANYO"),
    (r"^ACE25", "ACE"),
    (r"^A25L", "AMIC"),
    (r"^SST25", "SST"),
    (r"^M25P|^M45P|^ST25", "ST"),
]


def minipro_xml_manufacturer(name: str) -> str:
    upper = name.upper()
    for pattern, manufacturer in NOR_MANUFACTURERS:
        if re.match(pattern, upper):
            return manufacturer
    prefix = re.match(r"^[A-Za-z]+", upper)
    return prefix.group(0) if prefix else "GENERIC"


def clean_minipro_xml_name(raw: str) -> str | None:
    name = raw.strip()
    name = re.sub(r"\s*@.*$", "", name)
    name = re.sub(r"\(OTP\)", "", name, flags=re.I)
    name = re.sub(r"\s+", " ", name).strip()
    name = re.sub(
        r"(?:\s+|(?<=[A-Za-z]))(?:1\.2|1\.8|2\.5|3\.3|5\.0)V$",
        "",
        name,
        flags=re.I,
    ).strip()
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{1,31}", name):
        return None
    if not any(ch.isdigit() for ch in name):
        return None
    return name


def parse_xml_database_section(text: str, section: str) -> str | None:
    parts = re.split(r"<database\b([^>]*)>", text)
    for index in range(1, len(parts), 2):
        if f'type="{section}"' in parts[index]:
            return parts[index + 1].split("</database>")[0]
    return None


def records_from_minipro_xml(
    sources_dir: Path, manifest: dict
) -> tuple[list[Record], Counter]:
    path = sources_dir / "minipro-gitlab" / manifest["minipro-xml"]["path"]
    text = path.read_text(encoding="utf-8", errors="replace")
    header = text[:4096].lower()
    if "gnu general public license" not in header or "version 3" not in header:
        raise RuntimeError("minipro-gitlab infoic.xml is no longer GPL-3.0-or-later")
    cleaned_text = re.sub(r"<!--.*?-->", "", text, flags=re.S)
    body = parse_xml_database_section(cleaned_text, "INFOICT76")
    if body is None:
        raise RuntimeError("minipro-gitlab infoic.xml has no INFOICT76 database section")
    origin = provenance(manifest, "minipro-xml")
    counts: Counter[str] = Counter()
    candidates: dict[str, Counter[tuple[str, int, int, str]]] = defaultdict(Counter)
    display_names: dict[str, str] = {}

    for match in re.finditer(r"<ic\b(.*?)/>", body, re.S):
        attrs = dict(
            re.findall(r'([A-Za-z_][A-Za-z0-9_]*)\s*=\s*"([^"]*)"', match.group(1))
        )
        if attrs.get("protocol_id") != "0x03":
            continue
        try:
            chip_id = int(attrs.get("chip_id", "0") or "0", 0)
            size = int(attrs.get("code_memory_size", "0") or "0", 0)
            page = int(attrs.get("page_size", "0") or "0", 0)
            voltages = int(attrs.get("voltages", "0") or "0", 0)
        except ValueError:
            counts["invalid-field"] += 1
            continue
        if chip_id == 0 or chip_id >> 24:
            counts["invalid-id"] += 1
            continue
        if size < 4096 or (size & (size - 1)):
            counts["invalid-size"] += 1
            continue
        if page <= 0 or (page & (page - 1)) or page > 4096 or size % page:
            counts["invalid-page"] += 1
            continue
        voltage = XML_VOLTAGE_CODES.get(voltages & 0xFF)
        if voltage is None:
            counts["unknown-voltage"] += 1
            continue
        jedec = f"{chip_id & 0xFFFFFF:06X}"
        # Keep the actual page program window conservative: some XGecu XML
        # records store a larger internal buffer size instead of the 256 B page.
        effective_page = min(page, 256)
        for token in attrs.get("name", "").split(","):
            name = clean_minipro_xml_name(token)
            if name is None:
                counts["invalid-name"] += 1
                continue
            key = name.upper()
            display_names.setdefault(key, name)
            candidates[key][(jedec, size, effective_page, voltage)] += 1

    records: list[Record] = []
    multi_variant_names = 0
    for key in sorted(candidates):
        name = display_names[key]
        counter = candidates[key]
        # A few XML names list several JEDEC IDs or capacities. Keep one
        # record for each distinct (JEDEC, size, voltage) variant, but pick a
        # single conservative page size for duplicate geometries.
        by_variant: dict[tuple[str, int, str], Counter[int]] = defaultdict(Counter)
        for (jedec, size, page, voltage), count in counter.items():
            by_variant[(jedec, size, voltage)][page] += count
        variants = list(by_variant.items())
        if len(variants) > 1:
            multi_variant_names += 1
        # Same name with the same JEDEC/size but two voltage codes is
        # ambiguous; prefer the most frequent voltage variant.
        if len({(jedec, size) for (jedec, size, _), _ in variants}) < len(variants):
            by_voltage: dict[tuple[str, int], Counter[str]] = defaultdict(Counter)
            for (jedec, size, voltage), pages in variants:
                by_voltage[(jedec, size)][voltage] = sum(pages.values())
            chosen = {
                jd: max(sorted(counts.items()), key=lambda kv: kv[1])[0]
                for jd, counts in by_voltage.items()
            }
            variants = [
                ((jedec, size, voltage), pages)
                for (jedec, size, voltage), pages in variants
                if chosen.get((jedec, size)) == voltage
            ]
        for (jedec, size, voltage), pages in sorted(variants):
            page = min(sorted(pages.items()), key=lambda kv: (-kv[1], kv[0]))[0]
            block = 65536 if size >= 65536 and size % 65536 == 0 else 4096
            if size % block != 0:
                counts["unsupported-block"] += 1
                continue
            opcode = 0xD8 if block == 65536 else 0x20
            if size > 16 * 1024 * 1024:
                mfr = int(jedec[:2], 16)
                addr = (
                    "4winbond"
                    if mfr == 0xEF
                    else ("4spansion" if mfr == 0x01 else "4std")
                )
            else:
                addr = "3byte"
            records.append(
                Record(
                    family="SpiNor",
                    manufacturer=minipro_xml_manufacturer(name),
                    name=name,
                    size=size,
                    voltage=voltage,
                    jedec=jedec,
                    writable=1,
                    kind="nor",
                    args=f"page={page},addr={addr},block={block},op={opcode},chip_erase=1",
                    origins=[origin],
                )
            )
            counts["nor"] += 1
    counts["multi-variant-names"] = multi_variant_names
    return records, counts


def record_min_block(record: Record) -> int:
    m = re.search(r"(?:^|,)block=(\d+)", record.args)
    if m:
        return int(m.group(1))
    m = re.search(r"(?:^|,)bands=([^,]+)", record.args)
    if m:
        sizes = []
        for part in m.group(1).split(";"):
            fields = part.split(":")
            if len(fields) == 3:
                sizes.append(int(fields[1]))
        if sizes:
            return min(sizes)
    return 1 << 62


def align_xml_aliases(
    base_records: list[Record], xml_records: list[Record]
) -> tuple[list[Record], Counter]:
    """Fold XML records into already-covered names and reuse existing geometry.

    XML records are lower priority than flashrom/minipro/U-Boot records: a name
    already present in the other sources is never overwritten, and a new alias
    sharing an existing JEDEC ID/capacity uses that group's established
    geometry and voltage classification.
    """
    name_index: dict[str, list[Record]] = defaultdict(list)
    group_index: dict[tuple[str, str, int], list[Record]] = defaultdict(list)
    for record in base_records:
        if record.family != "SpiNor":
            continue
        name_index[record.name.casefold()].append(record)
        if record.jedec != "-":
            group_index[(record.family, record.jedec, record.size)].append(record)
    aligned: list[Record] = []
    counts: Counter[str] = Counter()
    for record in xml_records:
        existing_names = name_index.get(record.name.casefold())
        if existing_names:
            same = [
                item
                for item in existing_names
                if item.jedec == record.jedec
                and item.size == record.size
                and item.voltage == record.voltage
            ]
            if same:
                for origin in record.origins:
                    if origin not in same[0].origins:
                        same[0].origins.append(origin)
                counts["merged-origin"] += 1
                continue
            authoritative = any(
                not all("公开来源: u-boot " in origin for origin in item.origins)
                for item in existing_names
            )
            if authoritative:
                counts["name-conflict-skipped"] += 1
                continue
            counts["uboot-name-conflict-kept"] += 1
        peers = group_index.get((record.family, record.jedec, record.size))
        if peers:
            matching = [item for item in peers if item.voltage == record.voltage]
            base = min(matching or peers, key=record_min_block)
            assumed_voltage = any(
                "U-Boot 表未给出电压范围" in note for note in base.notes
            )
            record.manufacturer = base.manufacturer
            record.args = base.args
            if base.voltage != record.voltage and not assumed_voltage:
                record.voltage = base.voltage
                counts["voltage-adapted"] += 1
            counts["alias-aligned"] += 1
        aligned.append(record)
    return aligned, counts


def snander_macros(path: Path) -> dict[str, str]:
    macros: dict[str, str] = {}
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        m = re.match(r"\s*#define\s+([A-Za-z_][A-Za-z0-9_]*)\s+(0x[0-9A-Fa-f]+|\d+)\b", line)
        if m:
            macros[m.group(1)] = m.group(2)
    return macros


def records_from_snander(
    sources_dir: Path, manifest: dict
) -> tuple[list[Record], Counter]:
    path = sources_dir / "SNANDer" / manifest["snander"]["path"]
    text = path.read_text(encoding="utf-8", errors="replace")
    license_source = (sources_dir / "SNANDer" / "src" / "main.c").read_text(
        encoding="utf-8", errors="replace"
    )
    if "either version 2 of the License, or" not in license_source:
        raise RuntimeError("SNANDer source no longer declares GPL-2.0-or-later")
    macros = snander_macros(path)
    origin = provenance(manifest, "snander")
    records: list[Record] = []
    counts: Counter[str] = Counter()

    # Entries are not uniform: older parts have no dev_id_2 (2-byte ID only).
    # Scan each block from its opening brace to the matching closing brace.
    for block_start in (m.start() for m in re.finditer(r"\{\s*mfr_id\s*:", text)):
        depth = 0
        end = block_start
        while end < len(text):
            if text[end] == "{":
                depth += 1
            elif text[end] == "}":
                depth -= 1
                if depth == 0:
                    break
            end += 1
        block = text[block_start : end + 1]

        def field(name: str) -> str | None:
            m = re.search(r"%s\s*:\s*([^,\n]+)" % name, block)
            return m.group(1).strip() if m else None

        ptr_match = re.search(r'ptr_name\s*:\s*"([^"]+)"', block)
        ptr_name = ptr_match.group(1).strip() if ptr_match else None
        raw_values = {
            key: field(key) for key in ("mfr_id", "dev_id", "dev_id_2", "device_size", "page_size", "oob_size", "erase_size")
        }
        if not ptr_name or any(raw_values[key] is None for key in ("mfr_id", "dev_id", "device_size", "page_size", "oob_size", "erase_size")):
            counts["incomplete"] += 1
            continue
        vals = {key: resolve_c(value, macros) for key, value in raw_values.items() if value is not None}
        if any(vals.get(key) is None for key in ("mfr_id", "dev_id", "device_size", "page_size", "oob_size", "erase_size")):
            counts["unresolved"] += 1
            continue
        mfr_id = vals["mfr_id"]
        dev_id = vals["dev_id"]
        dev_id_2 = vals.get("dev_id_2")
        size = vals["device_size"]
        page_size = vals["page_size"]
        oob_size = vals["oob_size"]
        block_size = vals["erase_size"]
        assert None not in (mfr_id, dev_id, size, page_size, oob_size, block_size)
        assert mfr_id is not None and dev_id is not None and size is not None
        assert page_size is not None and oob_size is not None and block_size is not None
        if page_size <= 0 or block_size % page_size != 0 or size % block_size != 0:
            counts["unsupported-geometry"] += 1
            continue
        parts = ptr_name.strip().split(None, 1)
        if len(parts) != 2:
            counts["invalid-name"] += 1
            continue
        manufacturer, name = parts[0].upper(), parts[1].strip()
        notes = []
        if dev_id_2:
            jedec = f"{mfr_id & 0xFF:02X}{dev_id & 0xFF:02X}{dev_id_2 & 0xFF:02X}"
        else:
            jedec = "-"
            notes.append("备注: SNANDer 只提供 2 字节 ID，需手动选择型号")
        records.append(
            Record(
                family="SpiNand",
                manufacturer=manufacturer,
                name=name,
                size=size,
                voltage="3.3",
                jedec=jedec,
                writable=1,
                kind="nand",
                args=(
                    f"page={page_size},oob={oob_size},ppb={block_size // page_size},"
                    f"ecc={oob_size},on_die=1"
                ),
                origins=[origin],
                notes=notes,
            )
        )
        counts["nand"] += 1
    return records, counts


def escape_tsv(value: str) -> str:
    return value.replace("\\", "\\\\").replace("\t", "\\t").replace("\n", "\\n").replace("\r", "\\r")


def unescape_tsv(value: str) -> str:
    out = []
    i = 0
    while i < len(value):
        ch = value[i]
        if ch == "\\" and i + 1 < len(value):
            nxt = value[i + 1]
            if nxt == "t":
                out.append("\t")
            elif nxt == "n":
                out.append("\n")
            elif nxt == "r":
                out.append("\r")
            elif nxt == "\\":
                out.append("\\")
            else:
                out.append("\\" + nxt)
            i += 2
        else:
            out.append(ch)
            i += 1
    return "".join(out)


def validate_fields(record: Record) -> list[str]:
    errors = []
    if not record.name:
        errors.append("empty name")
    if record.size <= 0:
        errors.append("non-positive size")
    if record.voltage not in VOLTAGES:
        errors.append(f"bad voltage {record.voltage!r}")
    if record.jedec != "-" and not re.fullmatch(r"[0-9A-F]{6}", record.jedec):
        errors.append(f"bad JEDEC {record.jedec!r}")
    if record.writable not in (0, 1):
        errors.append(f"bad writable {record.writable}")
    if not any(line.startswith("公开来源: ") and "https://" in line for line in record.metadata):
        errors.append("missing public source URL")
    if record.kind == "nor":
        addr = r"(3byte|4std|4winbond|4spansion)"
        m = re.fullmatch(
            rf"page=(\d+),addr={addr},block=(\d+),op=(\d+),chip_erase=([01])",
            record.args,
        )
        if m:
            block = int(m.group(3))
            if block < 4096 or (block & (block - 1)) != 0:
                errors.append("NOR block size is not a power of two >= 4 KiB")
            elif record.size % block != 0:
                errors.append("NOR block does not divide size")
        else:
            mb = re.fullmatch(
                rf"page=(\d+),addr={addr},bands=([0-9:;]+),ops=([0-9:;]+),chip_erase=([01])",
                record.args,
            )
            if not mb:
                errors.append(f"bad NOR geometry {record.args!r}")
            else:
                cursor = 0
                band_sizes: set[int] = set()
                for part in mb.group(3).split(";"):
                    try:
                        start, unit, count = (int(x) for x in part.split(":"))
                    except ValueError:
                        errors.append("bad NOR band tuple")
                        break
                    if start != cursor or unit < 4096 or (unit & (unit - 1)) != 0 or count <= 0:
                        errors.append("invalid NOR band layout")
                        break
                    band_sizes.add(unit)
                    cursor += unit * count
                else:
                    if cursor != record.size:
                        errors.append("NOR bands do not cover chip size")
                op_sizes: set[int] = set()
                for part in mb.group(4).split(";"):
                    try:
                        size, opcode = (int(x) for x in part.split(":"))
                    except ValueError:
                        errors.append("bad NOR ops tuple")
                        break
                    if not (0 <= opcode <= 255):
                        errors.append("NOR opcode out of range")
                        break
                    op_sizes.add(size)
                if not band_sizes.issubset(op_sizes):
                    errors.append("NOR band sizes missing erase opcodes")
    elif record.kind == "i2c":
        m = re.fullmatch(r"addr_bytes=([12]),page=(\d+),mask=([0-7]),high=(none|c1025|c515)", record.args)
        if not m:
            errors.append(f"bad I2C geometry {record.args!r}")
        elif int(m.group(2)) > 256:
            errors.append("I2C page too large")
    elif record.kind == "mw":
        m = re.fullmatch(r"org=(8|16),addr=(\d+)", record.args)
        if not m:
            errors.append(f"bad Microwire geometry {record.args!r}")
        else:
            org, addr = int(m.group(1)), int(m.group(2))
            if record.size * 8 != org * (1 << addr):
                errors.append("Microwire size/org/addr mismatch")
    elif record.kind == "nand":
        m = re.fullmatch(r"page=(\d+),oob=(\d+),ppb=(\d+),ecc=(\d+),on_die=([01])", record.args)
        if not m:
            errors.append(f"bad NAND geometry {record.args!r}")
    elif record.kind == "spieeprom25":
        m = re.fullmatch(r"page=(\d+),addr_bytes=([123]),a8=([01]),chip_erase=([01])", record.args)
        if not m:
            errors.append(f"bad SPI EEPROM 25xx geometry {record.args!r}")
    elif record.kind == "spieeprom95":
        m = re.fullmatch(r"page=(\d+),addr_bytes=([123]),a8=([01])", record.args)
        if not m:
            errors.append(f"bad SPI EEPROM 95xx geometry {record.args!r}")
    elif record.kind == "dataflash45":
        m = re.fullmatch(r"page=(\d+),full_erase=([01])", record.args)
        if not m:
            errors.append(f"bad DataFlash geometry {record.args!r}")
        elif record.size % int(m.group(1)) != 0:
            errors.append("DataFlash page does not divide size")
    elif record.kind == "swd":
        m = re.fullmatch(r"page=(\d+)", record.args)
        if not m:
            errors.append(f"bad SWD ARM geometry {record.args!r}")
    elif record.kind != "unsupported":
        errors.append(f"unknown geometry kind {record.kind!r}")
    for field_name in ("manufacturer", "name"):
        value = getattr(record, field_name).lower()
        if any(term in value for term in BANNED_TERMS):
            errors.append(f"banned term in {field_name}")
    for line in record.metadata:
        lowered = line.lower()
        if any(term in lowered for term in BANNED_TERMS):
            errors.append("banned term in metadata")
    return errors


def build(sources_dir: Path) -> tuple[list[Record], Counter, dict[str, Counter]]:
    manifest = load_manifest()
    all_records: list[Record] = []
    per_source: dict[str, Counter] = {}
    for name, fn in (
        ("minipro", records_from_minipro),
        ("flashrom", records_from_flashrom),
        ("snander", records_from_snander),
        ("u-boot", records_from_uboot),
    ):
        records, counts = fn(sources_dir, manifest)
        all_records.extend(records)
        per_source[name] = counts

    xml_records, xml_counts = records_from_minipro_xml(sources_dir, manifest)
    xml_records, align_counts = align_xml_aliases(all_records, xml_records)
    xml_counts.update(align_counts)
    all_records.extend(xml_records)
    per_source["minipro-xml"] = xml_counts

    # Merge identical records from independent public tables, preserving all
    # provenance lines.  U-Boot does not carry voltage data, so fold its rows
    # into an existing flashrom/SNANDer record with the same JEDEC ID and size
    # instead of manufacturing a second voltage variant.
    merged: dict[tuple, Record] = {}
    by_jedec_size: dict[tuple, Record] = {}
    for record in all_records:
        is_uboot = any("公开来源: u-boot " in line for line in record.origins)
        if is_uboot and record.jedec != "-":
            existing = by_jedec_size.get((record.family, record.jedec, record.size))
            if existing is not None:
                for origin in record.origins:
                    if origin not in existing.origins:
                        existing.origins.append(origin)
                if record.name.casefold() != existing.name.casefold():
                    alias_line = f"同 ID 别名补充: {record.name}"
                    if alias_line not in existing.metadata:
                        existing.notes.append(alias_line)
                continue
        key = record.identity
        existing = merged.get(key)
        if existing is None:
            merged[key] = record
            if record.jedec != "-":
                by_jedec_size.setdefault((record.family, record.jedec, record.size), record)
        else:
            for origin in record.origins:
                if origin not in existing.origins:
                    existing.origins.append(origin)
    records = sorted(
        merged.values(),
        key=lambda r: (r.family, r.manufacturer, r.name.casefold(), r.jedec, r.size, r.voltage),
    )
    for record in records:
        errors = validate_fields(record)
        if errors:
            raise RuntimeError(f"{record.name}: {'; '.join(errors)}")
    return records, Counter(len(r.origins) for r in records), per_source


def write_tsv(records: list[Record], per_source: dict[str, Counter], out: Path) -> None:
    lines = [
        "# OmniProg-rs public chip overlay",
        "# Generated by tools/build_chip_db.py from GPL-compatible public chip tables (see tools/chip_db_sources.json).",
        f"# Unique public records: {len(records)}",
    ]
    for name, counts in per_source.items():
        parts = ", ".join(f"{key}={value}" for key, value in sorted(counts.items()))
        lines.append(f"# {name}: {parts}")
    lines.append("# Every non-comment row carries a pinned '公开来源:' metadata line.")
    lines.append(
        "# columns: source\tfamily\tmanufacturer\tname\tsize\tvoltage\tjedec\twritable\tgeom_kind\tgeom_args\tmetadata"
    )
    for record in records:
        fields = [
            SOURCE_LABEL,
            record.family,
            record.manufacturer,
            record.name,
            str(record.size),
            record.voltage,
            record.jedec,
            str(record.writable),
            record.kind,
            record.args,
            escape_tsv("\n".join(record.metadata)),
        ]
        lines.append("\t".join(fields))
    out.write_text("\n".join(lines) + "\n", encoding="utf-8", newline="\n")


def check_tsv(path: Path) -> int:
    text = path.read_text(encoding="utf-8")
    lowered = text.lower()
    for term in BANNED_TERMS:
        if term in lowered:
            print(f"ERROR: banned proprietary reference {term!r}", file=sys.stderr)
            return 1
    records: list[Record] = []
    for line_no, line in enumerate(text.splitlines(), 1):
        if not line or line.startswith("#"):
            continue
        cols = line.split("\t")
        if len(cols) != 11:
            print(f"ERROR: line {line_no}: expected 11 columns, got {len(cols)}", file=sys.stderr)
            return 1
        source, family, manufacturer, name, size, voltage, jedec, writable, kind, args, metadata = cols
        if source != SOURCE_LABEL:
            print(f"ERROR: line {line_no}: unexpected source {source!r}", file=sys.stderr)
            return 1
        try:
            record = Record(
                family=family,
                manufacturer=manufacturer,
                name=name,
                size=int(size),
                voltage=voltage,
                jedec=jedec,
                writable=int(writable),
                kind=kind,
                args=args,
                origins=[m for m in unescape_tsv(metadata).splitlines() if m],
            )
        except ValueError as exc:
            print(f"ERROR: line {line_no}: {exc}", file=sys.stderr)
            return 1
        errors = validate_fields(record)
        if errors:
            print(f"ERROR: line {line_no} ({name}): {'; '.join(errors)}", file=sys.stderr)
            return 1
        records.append(record)
    if len(records) < MIN_RECORDS:
        print(f"ERROR: only {len(records)} records; require at least {MIN_RECORDS}", file=sys.stderr)
        return 1
    families = Counter(r.family for r in records)
    print(f"OK: {len(records)} public records")
    for family, count in sorted(families.items()):
        print(f"  {family}: {count}")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--sources",
        type=Path,
        help="directory containing minipro/, minipro-gitlab/, flashrom/, SNANDer/ and u-boot/ checkouts",
    )
    parser.add_argument("--out", type=Path, default=Path("data/chips_imported.tsv"))
    parser.add_argument("--check", type=Path, help="validate an existing TSV and exit")
    args = parser.parse_args()
    if args.check:
        return check_tsv(args.check)
    if not args.sources:
        parser.error("--sources is required unless --check is used")
    records, origin_counts, per_source = build(args.sources)
    write_tsv(records, per_source, args.out)
    print(f"Wrote {len(records)} records to {args.out}")
    for family, count in sorted(Counter(r.family for r in records).items()):
        print(f"  {family}: {count}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
