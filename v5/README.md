# SilkWarp v5 Native Core (`v5-native`)

SilkWarp v5 是完全独立的自研原生 Rust 串流内核子版本（`main` 分支保留稳定版 v4.0.0）。

## 核心架构突破
1. **0ms 零拖影独立硬件光标**：Windows DXGI Desktop Duplication 天然采集无光标桌面纹理，独立提取并 RLE 压缩/哈希缓存光标位图（Monochrome / Color / MaskedColor），客户端通过 Win32 `CreateIconIndirect` 渲染原生硬件 `HCURSOR`。
2. **不断流实时自适应码率（GCC-ABR）与动态 FEC**：基于单向排队延迟梯度与丢包率每 200ms 平滑调节码率与交织奇偶校验冗余，配合 Media Foundation `ICodecAPI` 在线热调码率，零黑屏、零进程重启。
3. **GPU 零拷贝硬件编解码与原生 Flip-Model 渲染**：`DXGI Duplication → D3D11 VideoProcessor (BGRA→NV12) → Media Foundation 硬件 MFT (H.264/HEVC) → AEAD 加密 UDP+FEC → MF 硬解 → D3D11 VideoProcessor (NV12→BGRA) → DXGI FLIP_DISCARD Waitable SwapChain`。兼容 Intel Arc/QSV、NVIDIA NVENC 与 AMD AMF。

## 目录结构
- `crates/sw-proto`：二进制线协议、独立光标位图编解码与缓存、交织自适应 FEC、GCC-ABR 拥塞控制器
- `crates/sw-transport`：X25519 + ChaCha20-Poly1305 AEAD 加密传输、分片/FEC 发送器与抖动缓冲/恢复接收器
- `crates/sw-capture-win`：Windows DXGI Desktop Duplication 无光标采集 + 光标形态提取
- `crates/sw-codec-win`：Windows Media Foundation 硬件编解码器（支持热改码率与强制关键帧）
- `crates/sw-render-win`：单进程 Win32 窗体 + D3D11 Flip-Model 零拷贝渲染 + 原生 `HCURSOR` + 键鼠捕获
- `crates/sw-host`：原生被控端可执行程序
- `crates/sw-client`：单进程原生主控端与本机端到端环回基准工具
- `apps/desktop-tauri`：Tauri v2 轻量桌面外壳脚手架

## 构建与测试
```powershell
cd v5
cargo test --workspace
cargo build --release --workspace
```

## 本机端到端环回实测
```powershell
# 终端 1：启动原生被控端（DXGI + MF 硬编 + 独立光标 + AEAD UDP）
cargo run --release -p sw-host -- --bind 127.0.0.1:19850 --codec h264 --bitrate-kbps 20000 --fps 60

# 终端 2：启动无头压测客户端（校验端到端硬解帧率、动态 ABR、延迟与光标通道）
cargo run --release -p sw-client -- --connect 127.0.0.1:19850 --bench-seconds 5

# 终端 2（图形模式）：打开原生 D3D11 Flip-Model 单进程远程窗口
cargo run --release -p sw-client -- --connect 127.0.0.1:19850
```
