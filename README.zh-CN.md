# OmniProg-rs

[![CI](https://github.com/physicsdolphin/OmniProg-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/physicsdolphin/OmniProg-rs/actions/workflows/ci.yml)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)

Rust 原生 Windows 编程器，包含 WinUI 3 桌面应用与 CLI。支持 CH341A
（WinUSB、libusb-win32、WCH 驱动三种后端）、CH347T/F（WCH 驱动）、
XTW-5（WinUSB）、XTW100/XTW100PRO 与 Minpro-I（libusb-win32）、EZP2025（免驱 HID）、
XTW-3（USB 大容量存储邮箱协议）以及无需硬件的 Mock 模拟器。

[English README](README.md)

> 界面支持中英文实时切换（默认中文）；预编译包尚未签名。

![OmniProg-rs 主窗口](docs/app-screenshot.png)

## 功能

- **任意范围操作**：按任意 `(偏移, 长度)` 读取、擦除、写入和校验，不限于整片。
- **读出/写入双缓冲**：只读读出缓冲与可编辑写入缓冲并排显示；HEX 视图支持逐字节差异着色、
  任意字节选区、半字节覆写、复制粘贴与填充。拔出重插、重连、自动探测及更换编程器/后端均保留
  双缓冲；更换芯片时同容量保留缓冲，容量变大则在末尾补 `0xFF`，容量变小时提示保留前半部分
  或清空双缓冲。
- **差分写入**：App 默认开启（CLI 默认也开启，`--full` 可关闭）。有完整读出基线时复用基线，
  否则按擦除单元实时读取，随后执行读改写并保留目标范围外的数据。
- **跳空写入**：独立开关（CLI `--skip-blank`）。从写入缓冲判定并跳过全 `0xFF` 页，其余页直接编程，
  不执行读改写或擦除；假设跳过区域在芯片上已为空。与差分写入同时勾选时不自动查空，仍按跳空写入
  执行并在日志提示，用户可先自行查空/擦除确认芯片为空。
  擦除按钮右键菜单另提供“跳空擦除”（CLI `erase --skip-blank`）：先读取受影响的 SPI NOR 擦除单元，
  仅擦除目标范围内含非 `0xFF` 数据的单元并跳过空白单元；局部范围仍通过 RMW 保留范围外数据。
- **芯片族**：SPI NOR（SFDP、3/4 字节地址、安全寄存器）、24xx I2C EEPROM、93xx Microwire、
  25xx/95xx SPI EEPROM、45xx DataFlash、SWD ARM（经 XTW-3 高级内存引擎）以及 SPI NAND
  （片上 ECC、坏块处理、spare 区编辑）。其余数据库条目可搜索查看但保持只读。
- **CH341A 传输**：事务级线协议、并发 IN 队列和三种驱动后端；SPI 时钟由 CH341A 硬件固定。
- **CH347 传输**：通过 WCH `CH341WDM` 驱动直接访问 CH347T/CH347F，支持 SPI 块读写、
  I2C 流、七档可选 SPI 时钟（30 MHz 至 468.75 kHz）、主机侧 SPI 速率自动训练和显式 SPI 模式
  选择（Mode 0–3；Mode 0 默认，Mode 3 会提示 CH347T 写入损坏风险）。短命令使用带自动释放
  片选的 `0xC2` 全双工路径，并在首次状态轮询前等待 350 µs。CH347T 在 60 MHz 读取时可能出现
  稀疏的 0→1 采样错误（Mode 3 与 Fast Read 均未改善，30 MHz 读取正常），因此可选基础速率上限为
  30 MHz，并像 XTW-5 一样提供“读取翻倍”/“写入翻倍”复选框：读取翻倍在数据读取阶段升一档
  （例如 30→60 MHz），启用 30 MHz + 读取翻倍会弹出风险警告；写入翻倍在编程/擦除阶段升一档，
  读回校验仍使用基础速率。自动训练覆盖最多 30 MHz 的基础档位，并在 30 MHz 通过后额外验证
  30 MHz + 读取翻倍（60 MHz）阶段（以 30 MHz 快照复读比对 1 MiB 范围，可捕获稀疏采样误码）；
  在 W25Q256FV 上通常选择 30 MHz。CLI 提供 `--read-boost`
  与 `--write-boost`。
- **XTW-5 传输**：独立 WinUSB 协议后端，支持 SPI 速率、VCC 覆盖、通道选择、基于 `0x38` 的
  分通道在位检测、`0x11` 硬件版本信息、可选的读写加速、主机侧 SPI 自动训练、跨通道复制及
  可选的设备端校验/查空。SPI 速率自动训练在原厂 XTW-5 固件上即可使用；可选的 36 MHz
  读取翻倍需要修改版固件（`.8R`+）。本项目不提供或分发任何 XTW-5 固件。
- **XTW100 / XTW100PRO 传输**：libusb-win32 后端，面向 2014 年的 XTW100 编程器（STM32F103
  固件内部执行 25 系列 SPI 与 24 系列 I2C 协议）。支持八档 SPI 时钟（36 MHz 至 281.25 kHz）、
  主机侧 SPI 速率自动训练、芯片检测、按页对齐读写和 SPI 整片擦除（24 系列擦除对任意范围写
  0xFF）。原厂协议没有电压、通道控制，也没有固件更新命令；本项目不附带其固件。
- **Minpro-I 传输**：面向瑶杰 Minpro-I（CH552G 主控）的 libusb-win32 后端，固件内部执行
  25 系列 SPI 与 24 系列 I2C 协议。Minpro-I 与 XTW100 共用 `1FC8:300B` VID/PID 和同一套
  libusb-win32 驱动，OmniProg-rs 通过 USB 端点布局区分两者（XTW100 为 `04/05/85`，Minpro-I
  `WinUSBComm` 为 `02/01/82` 大端命令包，`WinUSB1` 为 `01/02/81` 小端命令包），不会再把
  Minpro-I 误识别为 XTW100。支持芯片检测（含 legacy SPI subtype）、按页对齐读写、SPI 整片擦除、
  24 系列整片按页擦除及范围擦除、超过 16 MiB 芯片的 `00/0B` 四字节地址模式，以及 `00/0C`
  硬件版本/固件版本/序列号信息（连接信息中显示，CLI 可用 `info` 查看）。协议没有电压选择；
  原厂 GD32 `00/0D` 固件升级命令存在误刷风险且不适用于 CH552G（需硬件 DFU 与 WCHISPTool），
  本项目不接入也不附带固件。
- **EZP2025 传输**：面向瑶杰 EZP2025 免驱 HID 编程器（VID `C251` / PID `1C01`，厂商串
  `YaoJie-USBProg`，产品串 `WinUSBCom`，由 Windows 自带 `HidUsb` 驱动接管，设备管理器显示为
  “符合HID标准的供应商定义设备”）。固件内部执行 25/24/93/95 系列芯片协议，主机通过 64 字节
  HID Feature Report 发送配置、JEDEC ID、读写初始化、擦除/状态轮询、芯片族探测和结束命令，
  数据面使用 Feature Report 2–7 传输（最大 528 字节块）。支持 SPI NOR、24 系列 I2C EEPROM、
  93 系列 Microwire、25/95 系列 SPI EEPROM（由 OmniProg 芯片元数据映射，不附带原厂数据库）。
  SPI 整片擦除使用 `0x8000` 命令；固件没有扇区擦除，因此 SPI 局部擦除采用读取-整片擦除-恢复
  选区的读改写流程。App 增加 `EZP2025 (HID)` 接口项与 3.3V 配置/1.8V 适配器两种板型，选择
  1.8V 适配器或选中 1.8V 芯片时会进入与 CH341A/CH347 相同的物理转接器警告确认；启动自动探测
  与 HID 插拔通知均包含 EZP2025；CLI 支持 `--driver ezp2025`。EZP2025 参数栏提供与原厂一致的
  8 档编程速度选择（12MHz 至 95KHz；首项 `Auto train` 与绿色 `自动训练` 按钮接入与
  XTW-5/XTW100/CH347 相同的主机侧训练：以最慢的 95KHz 档位为安全基准，从 12MHz 起由高频向
  低频逐档持续探测多参考段，遇到首个通过档位即选用）、独立读 ID、扩展设置和批量自动烧录按钮。
  已对齐的原厂上位机
  功能包括：`0x01` 原始芯片 ID 读取；原始熔丝/加密位读写（`0x03`/`0x04`/`0x06`，最多 43 字节）；
  32 位小端序列号写入缓冲并在自动流程成功后按模式递增/递减；按地址加载文件（BIN/HEX/IHEX/EEP/
  SREC/S19/S28/S37/MOT，`.eep` 首字节自动识别 Intel HEX / S-Record，`.cap` 自动跳过前 2048 字节
  文件头）；写入缓冲支持字节、16 位小端字和随机非 0xFF 填充；自动序列增加“序列号”和“熔丝/加密”
  步骤；以及批量烧录模式（定时检测芯片在位，插入后按当前所选芯片执行自动序列，取出后等待下一颗，
  同一颗芯片不会重复烧录）。CLI 增加 `--ezp-speed`、`read-id`、`write --serial-number/
  --serial-offset` 与 `fuse read/write/lock-read/lock-write`；CLI `spi-train` 同样支持
  EZP2025。协议没有软件电压切换，1.8V 芯片必须使用 EZP2025 1.8V 转换器。本项目不附带原厂
  固件或数据库。
- **XTW-3 传输**：面向 CH32V 主控的 XTW-3 编程器，使用其 USB 大容量存储邮箱协议（枚举为小型
  可移动磁盘，VID `1A86` / PID `5722`，卷标 `YGSDTR`）。芯片检测、分块读取、按页对齐写入与
  擦除由设备固件执行，主机通过 `Write.Temp` / `Read.Temp` 收发带 CRC-16 的帧。支持全部厂商
  芯片类型：SPI NOR（类型 1）、24 系列 I2C EEPROM（类型 2）、25 系列 SPI EEPROM（类型 3）、
  AT45 DataFlash（类型 4）、93 系列 Microwire（类型 5）、95 系列 SPI EEPROM（类型 6）和
  SWD ARM（类型 7），并按芯片元数据发送电压/配置参数。整片擦除对类型 1/4/7 使用硬件 `0x32`
  阶段序列，对类型 2/3/5/6 使用 `0x35` 全 `0xFF` 流；按页写入/局部擦除会保留选区外字节。
  支持普通（CH1）和一拖二（CH1 与 CH2）模式、`0x38` 双通道芯片检测、`0x11`
  返回的硬件/固件/序列号信息；离线工程/板载存储辅助接口（`0x44` 配置上传，通道 1/类型 1 的
  `0x34`/`0x35` 读/写/校验）通过 CLI `xtw3-onboard-read/write/verify` 与 `xtw3-config-upload`
  提供。连接、信息查询、读取、无芯片检测和只读板载存储访问已在硬件上验证；写入/擦除/I2C/
  Microwire/EEPROM/DataFlash/SWD 与板载写入路径尚待配合目标芯片验证。原厂上位机没有 SPI
  频率切换命令（XTW-3 为固定固件时序）；离线工程管理界面、OTP/序列号字段与量产循环尚未实现。
  固件更新命令（`0xF0`–`0xF3`）封装在独立模块中，正常编程操作绝不会调用。App 的 XTW-3
  `固件更新` 按钮参照 XTW-5 流程：仅允许选择 `.iap` 固件包，并按原厂上位机格式校验容器（文件头、
  目录项及 `iap.bin` 范围），提取补齐的 `iap.bin` payload；格式非法时在接触设备前直接拒绝。
  只有点击确认后才会进入 BOOT 模式（`0xF0`）并刷写（1024 字节 `0xFF` 补齐的 `0xF1` 分块、`0xF3`
  MD5 校验、`0xF2` 重启）；点击取消则不发送任何命令。符合容器格式的自定义 `.iap` 固件包同样可用。
  该更新流程基于静态协议分析实现，尚未在硬件上验证；本项目不附带 XTW-3 固件，请仅使用与 XTW-3
  硬件匹配的 `.iap` 固件包并保留恢复手段。
- **多编程器标签页与自动分配**：顶栏左侧有 1–4 共四个固定宽度编号标签页，每页独立保存
  连接/会话、接口/板型/设备、XTW-5/XTW-3 参数、选中芯片、读写缓冲区、范围、HEX/安全寄存器
  视图、写入选项、日志等配置，来回切换不丢弃。选中的标签页为绿色加粗数字；未选中但已连接
  实机的标签页为浅蓝底；空闲槽位保持空心灰字。启动后自动执行一次多设备探测并在完成后停在
  标签页 1；主界面自动探测会扫描所有受支持的接口并列出全部已识别编程器设备（例如同时连接的
  CH347 与 XTW-3）：单台设备连接当前标签页，多台可打开设备按顺序自动分配到标签页 1–4
  （例如标签页 1 = CH347、标签页 2 = XTW-3），完成日志逐条列出各设备分配到的标签页；同型号
  多台设备按稳定设备标识（HID/WCH 接口路径、XTW-3 盘符或 USB 总线/地址）区分并分别占用
  标签页，保留各后端兼容的 1.8V 适配器板型选择，拔出其中一台时仅清理对应标签页；仅当
  所有实机都无法打开时才回退到 Mock 模拟器。
- **芯片数据库**：上游 GPL 数据库加公开覆盖表。覆盖表由 GPL 兼容的开源芯片表生成，共 4,153 条
  （其中 SPI NOR 2,438 条），覆盖 SPI NOR、I2C/Microwire/25xx/95xx EEPROM、45xx DataFlash、
  SWD ARM 目标、SPI NAND 及明确标注为暂不支持的系列，按 JEDEC ID 合并并支持别名搜索；每条记录
  都在元数据中保留固定版本的公开来源链接。
- **中英文界面**：可在标题栏实时切换中文/英文，已有日志、结果和对话框会同步刷新。
- **CLI**：复用同一核心引擎，提供 Mock 流程、CRC32、镜像转换和硬件冒烟命令。

## 下载与运行

预编译 Windows 包（`windows-x64` 与 `windows-arm64`）发布在
[Releases](https://github.com/physicsdolphin/OmniProg-rs/releases) 页面。
选择与系统架构匹配的便携 ZIP，解压后直接运行 `omniprog-app.exe`，无需安装；同一便携 ZIP
内同时包含 CLI `omniprog.exe`（不再单独发布 CLI ZIP）。ARM64 包在 Windows on ARM 上原生
运行，编程器支持取决于对应设备驱动是否提供 ARM64 版本。

构建未做 Authenticode 签名，Windows SmartScreen 可能提示警告。驱动不随包分发：

- **CH341A WinUSB**：用 [Zadig](https://zadig.akeo.ie/) 将接口 0 绑定到 WinUSB。
- **CH341A libusb** / **XTW100** / **Minpro-I**：安装 libusb-win32 驱动（`libusb0.sys`）；
  App 运行时加载 `libusb0.dll`。XTW100 与 Minpro-I 原厂驱动包都带有 libusb-win32 安装器，
  两者共用同一 VID/PID 与驱动，程序按实际 USB 端点布局区分设备。
- **CH341A WCH** / **CH347**：使用已安装的 WCH CH341PAR/CH341WDM 驱动（64 位
  `CH341W64.SYS`）。过旧的 32 位时代 CH341 驱动会导致 CH347 MI_02 无法启动；若 SPI
  接口缺失，请安装新版 CH341PAR 驱动包。
- **XTW-5**：使用 WinUSB，必要时同样用 Zadig 绑定。
- **EZP2025**：无需安装驱动，Windows 自带 `HidUsb` 驱动会将其识别为符合 HID 标准的供应商
  定义设备；使用 1.8V 芯片时请选择 EZP2025 1.8V 适配器板型并实际安装 1.8V 转换器。
- **XTW-3**：无需安装驱动，Windows 会将其显示为可移动大容量存储设备；连接前请关闭占用该盘符的
  官方上位机。

接芯片前请用万用表确认编程器座子的 VCC 与逻辑电平；5 V 编程器可能损坏 3.3 V/1.8 V 芯片。

## 从源码开始

环境：Windows x64 或 ARM64、Rust 1.95+（MSVC 工具链）及 Windows App SDK 构建前置条件。仓库中的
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
