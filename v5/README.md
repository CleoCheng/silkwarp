# SilkWarp v5 Native — 全平台原生极速远控内核（`v5-native` 独立分支）

> **分支隔离说明**：
> - `main` 分支稳定冻结为 **SilkWarp v4.0.0**（已发布 GitHub Release 与双国内更新镜像），本分支不会改动 `apps/desktop/` 或任何 v4.0.0 稳定文件。
> - `v5-native` 分支在顶层 `v5/` 目录内独立演进 **自研 Rust 10-Crate 极速串流内核 + 跨平台 27 接口 C99/C++17 通用引擎 (`sw-ffi`) + 四大系统原生客户端（Windows / macOS / Android / 鸿蒙 HarmonyOS NEXT）**。

---

## 核心架构与技术特性

1. **安全传输与双栈公网穿透**：
   - 基于 `X25519 + ChaCha20-Poly1305` 的 **1-RTT AEAD 加密握手**（1024-bit 滑动窗口防重放，局域网/回环实测握手仅 **2.4–2.8 ms**）；
   - 直连 **PSK 双向握手鉴权**（HMAC-SHA256 常量时间校验与活跃会话防抢占保护）；
   - **`SW5L` 局域网广播自动直连** + **IPv4/IPv6 双栈 Happy-Eyeballs 竞速** + **`SWR5` 零知识公网中继多节点降权容灾**（严格 IPv4 过滤防预算侵蚀）；
   - **`SW5U` 中继→直连后台无感升级**（每尝试独立 nonce 防 Karn RTT 畸变）+ **NAT 0ms 端口无缝迁移**。
2. **弱网抗波动全链路**：
   - **条带 XOR-FEC**（0ms 恢复连续突发丢包）+ **1-RTT 选择性 `NACK`**（48 帧环形 + 关键帧钉住槽，避免高 RTT 下触发巨型 IDR 风暴）；
   - **分路由动态令牌桶平滑 Pacing** + **GCC/RX 实测直锚 ABR**（`ICodecAPI` / `VTSessionSetProperty` 实时调码率 `0.8–80 Mbps`，切画质零黑屏、零重建解码器）；
   - 弱网**自适应分辨率缩放（ARS）**与主控一键**「原画锁定（`clarityLock`）」**。
3. **全栈视频与无头弹性采集**：
   - 硬件 **AV1 / HEVC / H.264** 三编解码自适应降级 + **YUV 4:4:4 (`AYUV`)** 真彩无损色度与 **BT.709 4:2:0** 安全回落；
   - **60 / 120 / 144 Hz** 高刷协商 + 播中远程分辨率热切与回退保护；
   - Windows 三级弹性采集管线：**DXGI Desktop Duplication → 零拷贝 GPU WGC → GDI 兜底**（内置 Frozen-DXGI 哨兵与高画质拉伸）；
   - 无头主机 **SudoVDA 轻量虚拟屏**按需拉起与一键安全部署 / 本地离线导入（严格 HTTPS 域名白名单 + 纯 Rust 防 Zip Slip/Bomb 解压 + 离线友好 Windows Authenticode 验签，**零第三方驱动二进制入库**）。
4. **原生交互、双向音频与隐私保护**：
   - **真 0ms 独立硬件光标通道**（64-bit 哈希去重 + 32-bit BGRA RLE 压缩单包直传，Windows `HCURSOR` / macOS `NSCursor`）；
   - **Win32 Raw Input 相对鼠标模式**（10 路径防锁死与 panic 无条件释放 `ClipCursor`）；
   - **双向 48 kHz 抗丢包音频**（纯 Rust 逐包自包含 IMA-ADPCM，WASAPI 环回采集 + 0–150% 增益 + 防打扰主机静音自动恢复 + **双向麦克风 DTX 静音零带宽**与会话级单调序号）；
   - **双向防回环文本 & PNG 图片剪贴板** + **加密 UDP 双向文件/文件夹 ZIP 流式传输**（防符号链接/路径穿越与 `.swpart` 断连即清）；
   - **被控物理屏隐私防窥黑屏**（零缓冲握手确认、GDI/安全桌面/连续黑屏自动熔断撤帘、断连与 panic 必还原）+ 可选 **Windows `LocalSystem` 服务模式**（支持锁屏/UAC 穿透与 `SendSAS`）；
   - **21 项自定义热键**冲突检测与播中热重载 + **HUD 实时诊断与传输控制条**。
5. **跨平台全端齐平（`sw-ffi` 27 接口严格 C99/C++17 ABI）**：
   - **Windows x64 / ARM64**：`DXGI/WGC` + `Media Foundation` 硬件零拷贝 + `D3D11 Flip-Model` + `WASAPI` + `Tauri v2` 轻量桌面壳；
   - **macOS 13+ (Universal)**：`SwiftPM` + `VideoToolbox` 硬解/硬编 + `Metal` NV12 零拷贝渲染 + `NSCursor` + `AVAudioEngine` + `ScreenCaptureKit` 被控端；
   - **Android 10+ (`arm64-v8a` / `x86_64`)**：`Kotlin` + `NDK CMake JNI` + `MediaCodec KEY_LOW_LATENCY=1` GPU Surface 直出 + `AudioTrack` 低延迟 + 多点压感直触/虚拟触控板双模式；
   - **鸿蒙 HarmonyOS NEXT (API 12+)**：`ArkTS` + `C++ NAPI` + `OH_VideoDecoder (AVCodec)` 直出 `XComponent OHNativeWindow` + `OHAudioRenderer FAST`。

---

## 本地硬件回环基准参考（2560×1440）

| 编码格式 | 1-RTT 握手 | 硬件管线 | 平均解码耗时 | 丢帧 | 无重启 ABR 热切 |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **HEVC** | `2.40 ms` | HW Zero-Copy D3D11 (`zero_copy_d3d=true`) | `0.61 ms` | `0` | `20M → 25.2M → 10M` (`applied_live=true`) |
| **H.264** | `2.81 ms` | HW Zero-Copy D3D11 (`zero_copy_d3d=true`) | `0.64 ms` | `0` | `20M → 22.5M → 10M` (`applied_live=true`) |
| **C-ABI** | `1-RTT` | `sw_ffi.dll` / `libsw_ffi.a` / `libsw_ffi.so`（27 接口） | 视频 + 双向音频 + 光标 + 触控 + 文件/图片端到端通过 | `0` | 支持 `sw_client_set_bitrate_live` / `sw_client_reconfig_stream` |

---

## 仓库目录结构（10-Crate Rust Workspace + 模块化前后端）

```text
v5/
├── Cargo.toml                           # 10-Crate Rust Workspace
├── crates/
│   ├── sw-proto/                        # 线协议、条带 XOR-FEC、GCC-ABR、PSK-HMAC、独立光标、48kHz IMA-ADPCM、剪贴板与文件传输协议
│   ├── sw-transport/                    # 1-RTT AEAD UDP 传输内核
│   │   └── src/
│   │       ├── lib.rs                   # 会话主收发、宿主握手与双栈监听
│   │       ├── crypto.rs                # X25519 + ChaCha20-Poly1305 AEAD、1024-bit 防重放与 SW5U PSK-HMAC
│   │       ├── fec.rs                   # 48 帧 NACK 环形缓存（关键帧钉住）、路由自适应 Pacing 与 ReceiverTelemetry
│   │       ├── dial.rs                  # 双栈解析、SW5L 局域网发现、Happy-Eyeballs 3-Path 建连与 SW5U 升直连探针
│   │       ├── clipboard.rs             # 双向文本与 PNG 图片防回环剪贴板同步
│   │       ├── file_transfer.rs         # 全双工加密 UDP 文件发送/接收状态机
│   │       ├── zip_packer.rs            # 纯 Rust 流式文件夹 ZIP 打包与安全限额守卫
│   │       └── tests.rs                 # 传输层回归与模拟弱网压测套件
│   ├── sw-relay/                        # 无状态零知识公网 UDP 中继服务器（SWR5，支持 Linux / Windows）
│   ├── sw-audio-win/                    # Windows WASAPI 48kHz 环回采集、低延迟播放、主机静音保护与麦克风采集
│   ├── sw-capture-win/                  # Windows DXGI / GPU WGC / GDI 三级采集、多屏热切、SudoVDA 虚拟屏与独立光标
│   ├── sw-codec-win/                    # Media Foundation 硬件 AV1/HEVC/H.264 + YUV 4:4:4 零拷贝编解码与实时 ABR
│   ├── sw-render-win/                   # 单进程 D3D11 Flip-Model Waitable SwapChain、0ms HCURSOR、HUD 控制条与 21 项热键
│   ├── sw-ffi/                          # 全平台 27 接口严格 C99/C++17 ABI 通用引擎（include/silkwarp_v5.h）
│   │   └── src/
│   │       ├── lib.rs                   # 27/27 extern "C" 门面入口（全部带 catch_unwind 守卫与 pub use 重导出）
│   │       ├── types.rs                 # C-ABI 常量、回调 typedef、#[repr(C)] 结构体、重入守卫与原子诊断态
│   │       ├── transfer.rs              # 路径/符号链接安全校验、48kHz DTX 麦克风打包与文件/图片剪贴板会话状态机
│   │       ├── pump.rs                  # 异步会话泵、RAII AbortOnDrop SW5U 升直连与自动/手动重连状态机
│   │       └── tests.rs                 # 全量无头 C-ABI 回归测试套件
│   ├── sw-host/                         # Windows 原生受控端守护进程（支持用户态与 LocalSystem 服务模式）
│   │   └── src/
│   │       ├── main.rs                  # 服务分发、双栈伴随监听、跨抢占资源托管与采集-编码主热路径
│   │       ├── cli.rs                   # CLI 参数（脱敏 Debug）、服务配置映射与命名停止事件监听
│   │       ├── input.rs                 # Win32 SendInput 注入、触控转鼠标、UIPI 诊断与安全桌面切换
│   │       ├── control.rs               # 异步 NACK 信号量、拓扑/编码器同步、专用 RX 任务与控制信令分发
│   │       ├── file_receiver.rs         # 受控端加密文件接收与非 SystemProfile 桌面解析
│   │       ├── privacy_curtain.rs       # 物理屏防窥黑屏窗口生命周期与安全熔断
│   │       ├── service.rs               # Windows LocalSystem 服务安装/受保护目录校验与会话拉起
│   │       └── tests.rs                 # 受控端策略、NACK 与命名停机事件单测
│   └── sw-client/                       # Windows 原生单进程极速主控端
│       └── src/
│           ├── main.rs                  # 解码器/窗口装配、UDP 批收包、FEC/NACK 与 D3D11 零拷贝呈现主循环
│           ├── cli.rs                   # CLI 参数（脱敏 Debug）、编解码自动降级与画质/缩放标签纯函数
│           ├── session_ops.rs           # RTT 自适应时序、分辨率热切、麦克风工作线程、HUD/Win32 事件与非阻塞重连/升级
│           ├── file_sender.rs           # 主控端文件发送队列与下载目录解析
│           └── tests.rs                 # 主控端时序、热键提示、相对鼠标与解码器重建计划单测
├── apps/
│   ├── desktop-ui/                      # React 19 + TypeScript + Vite v5 桌面控制台
│   │   └── src/
│   │       ├── App.tsx                  # 顶层状态容器、根级 Hook 保活与页签路由
│   │       ├── lib/bridge.ts            # Tauri IPC 桥接层与 21 项热键 Web 预览注册表
│   │       └── components/              # BrandLogo、LoginView、SidebarRail、DevicesPanel、PlatformsPanel、
│   │                                    # HostPanel、VirtualDisplayCard、DeviceModals、DesktopContextMenu、
│   │                                    # HotkeyConflictPanel、SessionOverlay、useGlobalContextMenu
│   └── desktop-tauri/                   # Tauri v2 原生桌面壳（29 项 IPC 命令 + 单一托盘）
│       └── src-tauri/src/
│           ├── lib.rs                   # Tauri Builder、托盘菜单、控制面命令与 29/29 命令注册
│           ├── models.rs                # 持久化会话、运行态/设备/音频/热键 DTO 与脱敏配置校验
│           ├── win_native.rs            # Win32 SCM/UAC/COM STA/RAII 句柄与跨平台兼容壳
│           ├── process.rs               # sw-host / sw-client 进程托管、优雅停机与服务管理命令
│           ├── updater.rs               # 独立 v5-latest.json 更新检测、SHA-256 校验与静默升级脚本
│           ├── system.rs                # SudoVDA 虚拟屏命令门面、WASAPI 音频列表与 21 项热键检测/覆盖
│           ├── vda_deploy.rs            # SudoVDA HTTPS 白名单下载、纯 Rust ZIP 防炸弹解压与 Authenticode 验签
│           └── tests.rs                 # Tauri 后端 20 项单测（叠加 vda_deploy 7 项 = 27 项）
├── platforms/
│   ├── macos/                           # SwiftPM 原生 macOS 主控/被控工程（VideoToolbox + Metal + NSCursor + ScreenCaptureKit）
│   ├── android/                         # Gradle KTS + NDK JNI + MediaCodec Surface + AudioTrack 工程
│   └── harmonyos/                       # DevEco Studio API 12+ ArkTS + C++ NAPI + AVCodec + XComponent + OHAudio 工程
└── scripts/
    ├── build-all-targets.ps1            # Windows 全量测试、Clippy、Release 与 UI 构建脚本
    └── build-unix-targets.sh            # macOS / Android / HarmonyOS NEXT 原生构建脚本
```

---

## 快速构建与自动化体检指南

### 1. Rust Workspace 全量测试、无头 `CI=true` 与严格 Clippy
```bash
# v5 10-Crate Workspace（197+ 单测，0 failed / 0 ignored，clippy -D warnings 0 警告）
cd v5
cargo test --workspace
CI=true cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# Tauri v2 桌面壳后端（27+ 单测，0 failed / 0 ignored，clippy -D warnings 0 警告）
cd apps/desktop-tauri/src-tauri
cargo test
CI=true cargo test
cargo clippy --all-targets -- -D warnings
```

### 2. C99 / C++17 ABI 校验与 Windows 全量构建
```bash
cd v5
printf '#include "crates/sw-ffi/include/silkwarp_v5.h"\nint main(void){return 0;}\n' \
  | gcc -x c -std=c99 -Wall -Wextra -Werror -pedantic -fsyntax-only -
printf '#include "crates/sw-ffi/include/silkwarp_v5.h"\nint main(){return 0;}\n' \
  | g++ -x c++ -std=c++17 -Wall -Wextra -Werror -pedantic -fsyntax-only -
cargo build --release --workspace
```

```powershell
# Windows 一键全量构建与可选本地硬件回环基准
powershell -ExecutionPolicy Bypass -File v5/scripts/build-all-targets.ps1 -RunBench
```

### 3. macOS / Android / 鸿蒙 HarmonyOS NEXT 原生构建
```bash
chmod +x v5/scripts/build-unix-targets.sh
./v5/scripts/build-unix-targets.sh macos
./v5/scripts/build-unix-targets.sh android
./v5/scripts/build-unix-targets.sh harmonyos
```

### 4. 五平台自动 CI 矩阵
每次推送至 `v5-native` 分支时，[`.github/workflows/v5-cross-platform.yml`](../.github/workflows/v5-cross-platform.yml) 自动并行验证并产出 5 路构建与回归门禁：
- `windows-x64`（Workspace 197+ 单测、`desktop-tauri` 27+ 单测、Clippy `-D warnings`、Release 二进制与桌面安装包）
- `linux-relay`（`sw-proto` / `sw-transport` / `sw-relay` Linux 编译与测试）
- `macos-universal`（Universal `libsw_ffi.a` + SwiftPM 原生工程）
- `android-apk`（`arm64-v8a` / `x86_64` NDK JNI `libsw_ffi.so` + Gradle APK）
- `harmonyos-core`（C99/C++17 ABI 与 HarmonyOS NAPI 核心构建校验）
