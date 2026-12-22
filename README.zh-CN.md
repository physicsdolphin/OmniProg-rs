# OmniProg-rs

[![CI](https://github.com/physicsdolphin/OmniProg-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/physicsdolphin/OmniProg-rs/actions/workflows/ci.yml)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)

Rust 原生 Windows 编程器，包含 WinUI 3 桌面应用与 CLI。支持 CH341A
（WinUSB、libusb-win32、WCH 驱动三种后端）、XTW-5（WinUSB）以及无需硬件的
Mock 模拟器。

[English README](README.md)

> 界面支持中英文实时切换（默认中文）；预编译包尚未签名。

![OmniProg-rs 主窗口](docs/app-screenshot.png)

## 功能

- **任意范围操作**：按任意 `(偏移, 长度)` 读取、擦除、写入和校验，不限于整片。
- **读出/写入双缓冲**：只读读出缓冲与可编辑写入缓冲并排显示；HEX 视图支持逐字节差异着色、
  任意字节选区、半字节覆写、复制粘贴与填充。
- **差分写入**：App 默认开启（CLI 默认也开启，`--full` 可关闭）。有完整读出基线时复用基线，
  否则按擦除单元实时读取，随后执行读改写并保留目标范围外的数据。
- **跳空写入**：独立开关（CLI `--skip-blank`）。从写入缓冲判定并跳过全 `0xFF` 页，其余页直接编程，
  不执行读改写或擦除；假设跳过区域在芯片上已为空。与差分写入同时勾选时不自动查空，仍按跳空写入
  执行并在日志提示，用户可先自行查空/擦除确认芯片为空。
- **芯片族**：SPI NOR（SFDP、3/4 字节地址、安全寄存器）、24xx I2C EEPROM、93xx Microwire、
  SPI NAND（片上 ECC、坏块处理、spare 区编辑）。其余数据库条目可搜索查看但保持只读。
- **CH341A 传输**：事务级线协议、并发 IN 队列和三种驱动后端；SPI 时钟由 CH341A 硬件固定。
- **XTW-5 传输**：独立 WinUSB 协议后端，支持 SPI 速率、VCC 覆盖、通道选择、可选的读写加速、
  SPI 自动训练、跨通道复制及可选的设备端校验/查空。部分扩展功能依赖兼容的 XTW-5 设备端固件；
  本项目不提供或分发任何 XTW-5 固件。
- **芯片数据库**：上游 GPL 数据库加公开覆盖表。覆盖表由 GPL 兼容的开源芯片表生成，共 4,148 条
  （其中 SPI NOR 2,438 条），覆盖 SPI NOR、I2C/Microwire EEPROM、SPI NAND 及明确标注为暂不支持的
  系列，按 JEDEC ID 合并并支持别名搜索；每条记录都在元数据中保留固定版本的公开来源链接。
- **中英文界面**：可在标题栏实时切换中文/英文，已有日志、结果和对话框会同步刷新。
- **CLI**：复用同一核心引擎，提供 Mock 流程、CRC32、镜像转换和硬件冒烟命令。

## 下载与运行

预编译 Windows 包发布在 [Releases](https://github.com/physicsdolphin/OmniProg-rs/releases) 页面。
解压便携 ZIP 后直接运行 `omniprog-app.exe`，无需安装；CLI 为 `omniprog.exe`。

构建未做 Authenticode 签名，Windows SmartScreen 可能提示警告。驱动不随包分发：

- **CH341A WinUSB**：用 [Zadig](https://zadig.akeo.ie/) 将接口 0 绑定到 WinUSB。
- **CH341A libusb**：安装 libusb-win32 驱动（`libusb0.sys`）；App 运行时加载 `libusb0.dll`。
- **CH341A WCH**：使用已安装的 WCH CH341 驱动。
- **XTW-5**：使用 WinUSB，必要时同样用 Zadig 绑定。

接芯片前请用万用表确认编程器座子的 VCC 与逻辑电平；5 V 编程器可能损坏 3.3 V/1.8 V 芯片。

## 从源码开始

环境：Windows x64、Rust 1.95+（MSVC 工具链）及 Windows App SDK 构建前置条件。仓库中的
`rust-toolchain.toml` 跟随最新 stable，并包含 `rustfmt` 和 `clippy`。

```powershell
# 无硬件运行 CLI
cargo run -p omniprog-cli -- --mock --chip nor read --out dump.bin --length 1024
cargo run -p omniprog-cli -- --mock --chip nor crc32 --offset 0 --length 0x100

# 构建并整理自包含 GUI（dist\omniprog-app-release）
powershell -NoProfile -ExecutionPolicy Bypass -File tools/build.ps1

# 构建 CLI
cargo build --locked --release -p omniprog-cli
```

`tools/build.ps1` 通过 `windows-reactor-setup` 将 Windows App Runtime 2.6.4 与 WebView2 文件
放到 `omniprog-app.exe` 同目录。首次构建前可选择运行
`python -I tools/fetch-reactor-runtime.py --workers 24` 预取运行时缓存。

## 测试

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
python -I tools/build_chip_db.py --check data/chips_imported.tsv
```

自动测试使用 Mock 编程器与内存芯片模拟器；真实 USB 路径、时序和具体芯片行为仍需在硬件上确认。

## 芯片数据库

内置数据库由三部分组成：

- `data/IMSProg.Dat`：来自上游 [IMSProg](https://github.com/bigbigmdm/IMSProg) 的未修改
  68 字节定长记录数据库（GPL-3.0-or-later，836 条）。
- `data/chips_imported.tsv`：由 `tools/build_chip_db.py` 从 GPL 兼容的公开芯片表
  （minipro `devices.h` 与 `infoic.xml`、flashrom、SNANDer、U-Boot）生成；固定提交见
  `tools/chip_db_sources.json`。
- `data/chip_corrections.tsv`：经数据手册核实的补充修正，在分组前去重合并时应用。

带 JEDEC ID 的条目按“系列 + ID + 容量 + 电压”合并，不同型号名作为可搜索别名保留；来源与
元数据显示在默认收起的“来源详情”中。正常构建和测试不需要上游源码检出，只有重新生成覆盖表时才需要。

## 目录结构

```
crates/omniprog-core       模型、数据库、镜像、规划、操作引擎、协议
crates/omniprog-transport  CH341A 后端与 XTW-5 USB 传输
crates/omniprog-app        WinUI 3 桌面应用
crates/omniprog-cli        命令行与 Mock 流程
crates/omniprog-testkit    内存编程器模拟器与测试辅助
data/                      内置芯片数据库与修正表
tools/                     构建、打包与芯片库生成脚本
docs/                      公开架构说明与截图
vendor/windows-reactor     本地补丁版 windows-reactor 0.101.0（MIT OR Apache-2.0）
```

主机端架构概览见 [docs/architecture.md](docs/architecture.md)。

## 当前限制

- 界面默认中文，可在运行时切换为英文。
- 部分传输、安全寄存器操作和 SPI NAND 路径的真机验证仍不完整；首次使用请先在可牺牲芯片上只读确认。
- 暂不支持的芯片系列保持只读。
- 本项目不包含、不链接、也不授权任何 XTW-5 固件；固件更新功能只接受用户自行提供的文件，
  请从设备厂商获取固件。
- 暂无安装器、代码签名和自动更新。

## 许可证与致谢

OmniProg-rs 以 **GPL-3.0-or-later** 发布，详见 [LICENSE](LICENSE)、[NOTICE.md](NOTICE.md) 与
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。

协议与数据库格式工作基于 Mikhail Medvedev 及贡献者的
[IMSProg](https://github.com/bigbigmdm/IMSProg)（GPL-3.0-or-later）。公开芯片覆盖表使用
minipro、flashrom、SNANDer 和 U-Boot 的数据，遵循各自 GPL 兼容许可；详见
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) 与 `licenses/`。
