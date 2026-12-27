# OmniProg-rs — Linux/macOS 工作台分支

[![CI](https://github.com/physicsdolphin/OmniProg-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/physicsdolphin/OmniProg-rs/actions/workflows/ci.yml)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)

Rust 原生 Linux/macOS 芯片编程器工作台与 CLI，支持 CH341A 与 XTW-5。界面基于
[Winio](https://github.com/compio-rs/winio) 原生后端：**Linux 使用 Qt 6，macOS 使用
AppKit**，不使用 Electron，也不使用 WebView。共享的 Rust 核心、传输层、CLI 与芯片数据库
已与 `main` 的 0.2.0 同步，工作台引擎提供相同的跨平台命令集。

[English README](README.md)

> 界面支持中英文实时切换（默认中文）；预编译包尚未签名。

![OmniProg-rs Linux/Qt 6 工作台](docs/app-screenshot.png)

## 发布流程拆分

Windows 继续保留 `main` 上成熟的 WinUI 3 / `windows-reactor` 应用与打包流程，使用
`vX.Y.Z` 标签发布。本跨平台分支负责 Linux/Qt 6 与 macOS/AppKit 工作台发布，使用
`vX.Y.Z-cross` 标签。两个分支共用同一工作区版本号、芯片数据库、核心与 CLI 命令。

## 功能

- **任意范围操作**：按任意 `(偏移, 长度)` 读取、擦除、写入和校验，不限于整片。
- **读出/写入双缓冲**：只读读出缓冲与可编辑写入缓冲并排显示；虚拟化 HEX 视图支持逐字节差异着色、
  任意字节选区、半字节覆写、复制粘贴、填充、跳转偏移以及双缓冲同步滚动。
- **诊断文本复制**：可在“编辑”菜单复制 HEX 选区、完整操作日志、结果以及当前芯片详情（含来源信息）。
- **差分写入**：App 默认开启（CLI 默认也开启，`--full` 可关闭）。有完整读出基线时复用基线，
  否则按擦除单元实时读取，随后执行读改写并保留目标范围外的数据。
- **跳空写入**：独立开关（CLI `--skip-blank`）。从写入缓冲判定并跳过全 `0xFF` 页，其余页直接编程，
  不执行读改写或擦除；假设跳过区域在芯片上已为空。
- **高级操作选项**：手动擦除可保留同一擦除单元内目标范围外的数据（`preserve_outside`）；
  也可禁用固件快速校验，强制逐字节完整读回校验。
- **芯片族**：SPI NOR（SFDP、3/4 字节地址、安全寄存器）、24xx I2C EEPROM、93xx Microwire
  与 SPI NAND（片上 ECC、坏块处理、spare 区编辑）可通过跨平台 CH341A/XTW-5 协议操作。
  0.2.0 数据库新增的 25xx/95xx SPI EEPROM、45xx DataFlash 与 SWD ARM 由同步的 XTW-3
  高级内存后端在 Windows 构建中操作；Linux/macOS 可搜索查看几何信息，但在原生后端实现前
  仍为只读。其余不支持的数据条目可搜索查看但保持只读。
- **镜像与缓冲**：支持 BIN、Intel HEX、Motorola S-record、ASUS CAP 与 EEP 文件读写；支持字节、
  16 位小端字与随机非 `0xFF` 填充；支持字节/DWORD 图案检查。
- **CH341A 传输**：事务级线协议、并发 IN 队列；Linux/macOS 通过 `nusb` 原生访问 USB
  （`usbfs` / `IOKit`）。Windows 构建的同一 crate 还包含 WinUSB、libusb-win32 与 WCH 驱动后端。
- **XTW-5 传输**：跨平台原生 USB 协议后端，支持 SPI 速率、VCC 覆盖、通道选择、逐通道 `0x38`
  在位检测、硬件版本读取、可选的读写加速、主机侧 SPI 自动训练、跨通道复制及设备端校验/查空。
  部分扩展功能依赖兼容的设备端固件；本项目不提供或分发任何 XTW-5 固件。
- **同步的 0.2.0 传输**：`omniprog-transport` crate、CLI 命令与工作台引擎现已包含 0.2.0
  新增后端（CH347、XTW-3、XTW100、Minpro-I、EZP2025、Yaojie 辅助代码），并映射各后端的
  板型与 SPI 速率档位。这些实现依赖 Windows 驱动/HID/U 盘 API，仅在 Windows 构建中编译；
  在 Linux/macOS 选择时会返回明确的 “only available on Windows” 错误。CLI 仍接受全部
  后端名称，便于脚本和 Mock 流程跨平台。Windows 专用扩展命令（EZP2025 速率索引/熔丝/锁、
  XTW-3 插槽/离线存储/配置）通过 CLI 与 transport/core API 提供，在 Linux/macOS 同样返回
  不可用错误。
- **SPI 训练**：支持 XTW-5（以及在 Windows 构建中支持 XTW100/CH347）的主机侧 SPI 速率
  自动训练，CLI 另支持 EZP2025 速率索引训练；兼容 XTW-5 固件支持固件内部 CRC32 快速校验、
  查空与图案检查。
- **芯片数据库**：上游 GPL 数据库加公开覆盖表（共 4,153 条，其中 SPI NOR 2,438 条），按 JEDEC ID
  合并，支持别名搜索与固定版本的公开来源元数据。
- **中英文界面**：可在运行时切换中文/英文，已有日志、结果和对话框同步刷新。
- **CLI**：复用同一核心，提供 Mock 流程、CRC32、镜像转换和硬件诊断命令，并包含同步的
  0.2.0 命令（`info`、`read-id`、`sockets`、`spi-train`、`fuse`、`xtw3-onboard-*`、
  写入序列号以及 `diag usb` / `diag probe-xtw5`）。

## 下载与运行

预编译包发布在 [Releases](https://github.com/physicsdolphin/OmniProg-rs/releases) 页面：

- **Linux x64**（标签 `v<version>-cross`）：`OmniProg-rs-v<version>-linux-x86_64.tar.gz` 与
  `OmniProg-rs-v<version>-linux-x86_64.deb`（`.deb` 架构 `amd64`）。
- **Linux arm64**（标签 `v<version>-cross`）：`OmniProg-rs-v<version>-linux-aarch64.tar.gz` 与
  `OmniProg-rs-v<version>-linux-aarch64.deb`（`.deb` 架构 `arm64`）。
  运行 `omniprog-workbench`（Qt 6 GUI）或 `omniprog`（CLI）。
- **macOS x64**（标签 `v<version>-cross`）：`OmniProg-rs-v<version>-macos-x86_64.zip`，
  包含 `OmniProg-rs.app` 与 `omniprog` CLI。
- **macOS arm64**（标签 `v<version>-cross`）：`OmniProg-rs-v<version>-macos-arm64.zip`，
  包含 `OmniProg-rs.app` 与 `omniprog` CLI。
- **Windows x64 / ARM64**：由 `main` 使用 `v<version>` 标签发布（WinUI 3 桌面应用；便携 ZIP 内包含 CLI）。

除 macOS 的 ad-hoc 签名外，构建尚未签名；macOS Gatekeeper 可能提示警告。

### Linux USB 权限

连接编程器前请安装 udev 规则（不要以 root 运行，也不要使用 `0666`）：

```sh
sudo install -m 0644 packaging/linux/udev/99-omniprog-xtw5.rules /etc/udev/rules.d/
sudo install -m 0644 packaging/linux/udev/99-omniprog-ch341a.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=usb --attr-match=idVendor=1a86
```

无桌面会话的专用组方案见 [packaging/linux/udev/README.md](packaging/linux/udev/README.md)。
`.deb` 会安装桌面会话规则并在安装时重载 udev。运行需要与包架构匹配的 Qt 6 Widgets 运行库，
建议安装 Noto Sans CJK 字体（`fonts-noto-cjk`）。

### macOS 说明

需要 macOS 11 或更新版本。AppKit 应用未启用沙盒，以便直接占用 USB 接口；新 USB 设备可能仍需在
“系统设置”中批准。发布 ZIP 默认只做 ad-hoc 签名，正式分发需要 Developer ID 签名与公证。

接芯片前请用万用表确认编程器座子的 VCC 与逻辑电平；5 V 编程器可能损坏 3.3 V/1.8 V 芯片。

## 从源码开始

环境：Rust 1.95+（见 `rust-toolchain.toml`）及平台构建工具：

- **Linux**：Qt 6 Widgets 开发包（`qt6-base-dev`、`qt6-base-dev-tools`、`libqt6widgets6`）、
  C++17 编译器与 `pkg-config`。
- **macOS**：Xcode Command Line Tools（AppKit / Objective-C++）。

```sh
# 无硬件运行 CLI
cargo run -p omniprog-cli -- --mock --chip nor read --out dump.bin --length 1024
cargo run -p omniprog-cli -- --mock --chip nor crc32 --offset 0 --length 0x100

# 运行原生 GUI（启动时选择明确的模拟器目标，默认未连接）
cargo run -p omniprog-workbench -- --device mock-xtw5f

# 构建发布二进制
cargo build --locked --release -p omniprog-workbench -p omniprog-cli
```

打包脚本（输出到 `dist/release/`）：

```sh
# Linux：便携 tar.gz + .deb（需要 dpkg-deb）
packaging/linux/package.sh

# macOS：.app 压缩包（需要 codesign/ditto；可设置 MACOS_SIGN_IDENTITY）
packaging/macos/package.sh
```

Windows 打包流程保留在 `main`（`tools/package-release.ps1`）。

## 测试

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
python -I tools/build_chip_db.py --check data/chips_imported.tsv
python -I tools/check_licenses.py
python -I tools/check_repo_files.py
```

自动测试使用 Mock 编程器与内存芯片模拟器；真实 USB 路径、时序和具体芯片行为仍需在硬件上确认。
CI 在 Linux（x64/arm64）与 macOS（x64/arm64）原生构建与测试，Linux 还用模拟器在
Xvfb 下对 GUI 做冒烟启动；Windows 构建由 `main` 的 CI 覆盖。

## 芯片数据库

内置数据库由三部分组成：

- `data/IMSProg.Dat`：来自上游 [IMSProg](https://github.com/bigbigmdm/IMSProg) 的未修改
  68 字节定长记录数据库（GPL-3.0-or-later，836 条）。
- `data/chips_imported.tsv`：由 `tools/build_chip_db.py` 从 GPL 兼容的公开芯片表
  （minipro `devices.h` 与 `infoic.xml`、flashrom、SNANDer、U-Boot）生成；固定提交见
  `tools/chip_db_sources.json`。
- `data/chip_corrections.tsv`：经数据手册核实的补充修正，在分组前应用。

带 JEDEC ID 的条目按“系列 + ID + 容量 + 电压”合并，不同型号名作为可搜索别名保留；来源与
元数据显示在默认收起的“来源详情 / Source details”面板中。

## 目录结构

```
crates/omniprog-core       模型、数据库、镜像、规划、核心操作与协议
crates/omniprog-transport  USB 传输（CH341A/XTW-5 跨平台；0.2.0 其余后端仅 Windows 编译）
crates/omniprog-engine     类型化命令/事件引擎、会话、令牌与版本化缓冲
crates/omniprog-platform   热插拔、休眠抑制、权限诊断与平台计时
crates/omniprog-workbench  Winio 原生工作台（Qt 6 / AppKit，crate 中保留 WinUI 3 后端）
crates/omniprog-cli        命令行与 Mock 流程
crates/omniprog-testkit    内存编程器模拟器与测试辅助
data/                      内置芯片数据库与修正表
packaging/                 Linux desktop/udev/图标及 macOS 打包资产
tools/                     芯片库、许可证/发布检查
docs/                      公开架构说明
```

主机端架构概览见 [docs/architecture.md](docs/architecture.md)。

## 当前限制

- 从 `main` 同步的、依赖 Windows 驱动/API 的传输（CH341A libusb/WCH、CH347、XTW100、
  Minpro-I、EZP2025、XTW-3）在具备原生平台实现前无法在 Linux/macOS 使用；Linux/macOS
  当前支持 CH341A 与 XTW-5。
- 部分传输、安全寄存器操作、SPI NAND 路径以及 macOS AppKit 后端的真机验证仍不完整；
  首次使用请先在可牺牲芯片上只读确认。
- 暂不支持的芯片系列保持只读。
- 本项目不包含、不链接、也不授权任何 XTW-5 固件；固件更新功能只接受用户自行提供的文件，
  请从设备厂商获取固件。
- 暂无安装器、代码签名和自动更新。

## 许可证与致谢

OmniProg-rs 以 **GPL-3.0-or-later** 发布，详见 [LICENSE](LICENSE)、[NOTICE.md](NOTICE.md) 与
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。

协议与数据库格式工作基于 Mikhail Medvedev 及贡献者的
[IMSProg](https://github.com/bigbigmdm/IMSProg)（GPL-3.0-or-later）。公开芯片覆盖表使用
minipro、flashrom、SNANDer 和 U-Boot 的数据，遵循各自 GPL 兼容许可。
