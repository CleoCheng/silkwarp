# SilkWarp v5 Native — 全平台原生极速远控内核（`v5-native` 独立分支）

> **分支隔离说明**：
> - `main` 分支稳定冻结为 **SilkWarp v4.0.0**（已发布 GitHub Release 与双国内更新镜像），本分支不会改动 `apps/desktop/` 或任何 v4.0.0 稳定文件。
> - `v5-native` 分支在顶层 `v5/` 目录内独立演进 **C 方案：自研 Rust 极速串流内核 + 跨平台 C-ABI 通用引擎 (`sw-ffi`) + 四大系统原生客户端（Windows / macOS / Android / 鸿蒙 HarmonyOS NEXT）**。

---

## 核心技术特性（对标 UU 远程架构上限）

1. **1-RTT 极速加密握手**：基于 `X25519 + ChaCha20-Poly1305 AEAD` 自定义 UDP 协议，实测局域网/回环握手仅 **2.4–2.8 ms**。
2. **真 0ms 独立硬件光标通道**：DXGI 抓屏剥离鼠标，64-bit 哈希去重 + 32-bit BGRA RLE 压缩单包直传，Windows 走原生 `HCURSOR`、macOS 走 Quartz `NSCursor`；彻底消除双光标拖影，弱网抖动时鼠标依然丝滑不冻结。
3. **无重启实时 ABR 码率热切换**：GCC 拥塞控制 + `ICodecAPI` / `VTSessionSetProperty` 实时调码率（`2.5–80 Mbps`）与动态条带 XOR-FEC（0ms 恢复连续突发丢包），切画质**零黑屏、零重建解码器**。
4. **48kHz 立体声超低延迟音频**：纯 Rust 抗丢包逐包自包含 IMA-ADPCM 编码（4:1 压缩，约 390 kbps，零 C 依赖跨四大平台），Windows 支持 WASAPI 环回与防打扰主机静音自动恢复。
5. **跨平台全端协同**：一套 Rust `sw-ffi` (`silkwarp_v5.h` 严格 C99/C++17 ABI) 驱动：
   - **Windows x64 / ARM64**：`DXGI` + `Media Foundation` 硬件零拷贝 + `D3D11 Flip-Model` + `WASAPI` + `Tauri v2` 轻量桌面壳
   - **macOS 13+ (Universal)**：`SwiftPM` + `VideoToolbox` 硬解/硬编 + `Metal` NV12 零拷贝渲染 + `NSCursor` + `AVAudioEngine` + `ScreenCaptureKit` 被控端
   - **Android 10+ (arm64-v8a / x86_64)**：`Kotlin` + `NDK CMake JNI` + `MediaCodec KEY_LOW_LATENCY=1` GPU Surface 直出 + `AudioTrack` 低延迟 + 多点压感直触/虚拟触控板双模式
   - **鸿蒙 HarmonyOS NEXT (API 12+)**：`ArkTS` + `C++ NAPI` + `OH_VideoDecoder (AVCodec)` 直出 `XComponent OHNativeWindow` + `OHAudioRenderer FAST`

---

## Intel Arc 130T 实机硬件回环基准数据（2560×1440）

| 编码格式 | 1-RTT 握手 | 硬件管线 | 平均解码耗时 | 丢帧 | 无重启 ABR 热切 | Release 体积 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| **HEVC** | `2.40 ms` | Intel QSV HW (`zero_copy_d3d=true`) | `0.61 ms` | `0` | `20M → 25.2M → 10M` (`applied_live=true`) | `sw-host.exe` **1.93 MB** |
| **H.264** | `2.81 ms` | Intel QSV HW (`zero_copy_d3d=true`) | `0.64 ms` | `0` | `20M → 22.5M → 10M` (`applied_live=true`) | `sw-client.exe` **1.84 MB** |
| **C-ABI** | `1-RTT` | `sw_ffi.dll` / `libsw_ffi.a` | 视频 + 音频 + 光标 + 触控端到端通过 | `0` | 支持 `sw_client_set_bitrate_live` | `sw_ffi.dll` **1.60 MB** |

---

## 仓库目录结构

```text
v5/
├── Cargo.toml                     # 9-Crate Rust Workspace
├── crates/
│   ├── sw-proto/                  # 线协议、条带 XOR-FEC、GCC-ABR、独立光标、48kHz IMA-ADPCM、触控与多屏协议
│   ├── sw-transport/              # 1-RTT X25519 + ChaCha20-Poly1305 AEAD UDP 会话引擎
│   ├── sw-audio-win/              # Windows WASAPI 48kHz 立体声环回采集、低延迟播放与主机静音保护
│   ├── sw-capture-win/            # DXGI Desktop Duplication + 多显示器热切换 + 独立光标提取
│   ├── sw-codec-win/              # Media Foundation 硬件 HEVC/H.264 零拷贝编解码 + ICodecAPI 实时 ABR
│   ├── sw-render-win/             # 单进程 D3D11 Flip-Model Waitable SwapChain + 0ms Win32 HCURSOR
│   ├── sw-ffi/                    # 全平台 C99 ABI 通用引擎（include/silkwarp_v5.h）
│   ├── sw-host/                   # Windows 原生受控端守护进程
│   └── sw-client/                 # Windows 原生单进程极速主控端（F5 静音 / F6-F8 热切码率 / F9 切屏）
├── apps/
│   ├── desktop-ui/                # 轻量 React 19 + TypeScript + Vite v5 控制台与悬浮会话舱
│   └── desktop-tauri/             # Tauri v2 原生桌面壳（管理 sw-host / sw-client）
├── platforms/
│   ├── macos/                     # SwiftPM 原生 macOS 主控/被控工程（VideoToolbox + Metal + NSCursor + ScreenCaptureKit）
│   ├── android/                   # Gradle KTS + NDK JNI + MediaCodec Surface + AudioTrack 工程
│   └── harmonyos/                 # DevEco Studio API 12+ ArkTS + C++ NAPI + AVCodec + XComponent + OHAudio 工程
└── scripts/
    ├── build-all-targets.ps1      # Windows 全量测试、Clippy、Release 与 UI 构建脚本
    └── build-unix-targets.sh      # macOS / Android / HarmonyOS NEXT 原生构建脚本
```

---

## 快速构建指南

### 1. Windows（Rust 核心 + `sw_ffi.dll` + v5 桌面界面）
```powershell
powershell -ExecutionPolicy Bypass -File v5/scripts/build-all-targets.ps1 -RunBench
```

### 2. macOS（Universal `libsw_ffi.a` + Swift 原生应用）
```bash
chmod +x v5/scripts/build-unix-targets.sh
./v5/scripts/build-unix-targets.sh macos
```

### 3. Android（`arm64-v8a` & `x86_64` JNI 共享库 + Gradle APK）
```bash
./v5/scripts/build-unix-targets.sh android
cd v5/platforms/android && ./gradlew assembleRelease
```

### 4. 鸿蒙 HarmonyOS NEXT（DevEco Studio API 12+）
```bash
./v5/scripts/build-unix-targets.sh harmonyos
# 然后在 DevEco Studio 中打开 v5/platforms/harmonyos 构建签名 HAP
```

### 5. 自动多平台 CI
每次推送至 `v5-native` 分支时，[`.github/workflows/v5-cross-platform.yml`](../.github/workflows/v5-cross-platform.yml) 自动并行验证并产出 Windows x64、macOS Universal、Android NDK 与 HarmonyOS NEXT C99/C++17 ABI 构建产物。
