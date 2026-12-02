# SilkWarp

面向自建服务器与高带宽中继的轻量级低延迟远程桌面与串流方案，致力于提供类网易 UU 远程的零配置开箱体验：登录后自动组网、后台静默部署硬件编码串流引擎，以及跨设备一键直连桌面。

## 核心架构

SilkWarp 采用三层混合架构（设计细节见 [架构设计与网络规划](docs/architecture.md)）：

1. **Tier 1 · 固定 IP 控制与信令面**：
   - 运行 **SilkWarp Control Plane**（零依赖 Python + SQLite WAL HTTP 服务与 Web 伴侣端）、**EasyTier**（`no_tun = true` 纯 RPC 协调节点）以及 **RustDesk `hbbs` + `rustdesk-api`**。
2. **Tier 2 · 高带宽中继与 WOL 网关**：
   - 运行 **EasyTier 私有中继枢纽**、**RustDesk `hbbr`** 与仅监听 Mesh 内网的 **SilkWarp WOL 网关**（`services/wol-helper/silkwarp_wol.py`），负责 P2P 受限时的加密流量中继与局域网远程唤醒。
3. **Tier 3 · 多端一体桌面客户端与独显被控端**：
   - 基于 **Electron + React + TypeScript + Tailwind CSS** 构建 Windows 客户端，内置 **EasyTier + Moonlight Portable**，支持管理员提权、一键后台静默安装 **Apollo (`v0.4.6`)** 与虚拟显示器、Cookie 会话免 PIN 自动配对与 **RustDesk** 运维兜底。

## 目录结构

```text
silkwarp/
├── apps/
│   └── desktop/                           # SilkWarp Electron + React 桌面客户端源码
├── configs/
│   ├── README.md                          # 多端接入说明与参数模板
│   ├── easytier-coord-aliyun.toml.example # 纯 RPC 协调节点配置模板
│   ├── easytier-relay-r720.toml.example   # 私有中继枢纽配置模板
│   └── easytier-node.toml.example         # 被控端 / 主控端节点配置模板
├── docs/
│   ├── architecture.md                    # 三层混合架构拓扑、端口与安全边界说明
│   └── self-host-quickstart.md            # 单机简化 / 双机分离一键自建部署指南
├── scripts/
│   ├── deploy-signaling-aliyun.sh         # Tier 1 信令节点部署脚本
│   ├── deploy-control-plane-aliyun.sh     # 控制中心与 Nginx 片段部署脚本
│   ├── deploy-rustdesk-api-aliyun.sh      # RustDesk API + Nginx HTTPS 部署脚本
│   ├── deploy-relay-r720.sh               # Tier 2 中继枢纽 + WOL 网关部署脚本
│   ├── export-private-config.ps1          # 旧电脑导出加密的私有配置迁移包
│   ├── import-private-config.ps1          # 新电脑导入迁移包（只写入被 git 忽略的路径）
│   ├── install-selfhost.sh                # Linux 一键自建服务端安装入口（自动密钥/证书）
│   ├── prepare-desktop-assets.ps1         # 下载/准备桌面端内置第三方运行时资源
│   ├── private-bundle-common.ps1          # 迁移包加解密公共函数
│   ├── push-r720-relay.ps1                # 推送环境配置与密钥并远程部署中继节点
│   ├── selfhost_config.py                 # 自建端配置规划、校验与模板生成器
│   ├── setup-windows-host.ps1             # Windows 被控端命令行初始化脚本
│   ├── setup-windows-client.ps1           # Windows 主控端命令行配置生成脚本
│   └── verify-silkwarp.ps1                # DNS、端口连通性与本地 Mesh 路由检查
├── server/
│   └── control-plane/                     # 控制中心后端 API、Web UI 与单元测试
├── services/
│   └── wol-helper/
│       └── silkwarp_wol.py                # Wake-on-LAN 内网唤醒网关
├── .env.example                           # 服务端环境变量配置模板
└── silkwarp.config.example.json           # 客户端 / 开发环境外部配置模板
```

## 快速开始（换机调试 / 开箱即用）

本仓库源码不包含任何个人域名、IP、端口、密钥或安装包。在另一台开发机拉取代码后，按以下步骤即可直接恢复本地环境：

1. **克隆代码仓库**
   ```bash
   git clone https://github.com/CleoCheng/silkwarp.git
   cd silkwarp
   ```

2. **恢复本地配置文件（git-ignored）**
   - 推荐用加密迁移包一次搬完旧电脑上被忽略的私有文件：`silkwarp.config.json`、`secrets/`、`.env*`、本地服务器文档、桌面端外置配置和 git 身份，可选 `~/.ssh`。迁移包不含依赖、构建产物和每台设备各自的登录状态。
     ```powershell
     # 旧电脑（仓库根目录，先 git pull）：生成加密包，默认放在桌面
     powershell -ExecutionPolicy Bypass -File .\scripts\export-private-config.ps1 -IncludeSsh
     # 新电脑：先预览再导入。已存在且内容不同的文件默认保留，加 -Force 覆盖前会先备份
     powershell -ExecutionPolicy Bypass -File .\scripts\import-private-config.ps1 -Bundle <加密包路径> -ListOnly
     powershell -ExecutionPolicy Bypass -File .\scripts\import-private-config.ps1 -Bundle <加密包路径>
     ```
   - 也可以手动从旧电脑复制仓库根目录的 **`silkwarp.config.json`** 到新电脑仓库根目录（或复制模板后填入你的服务器地址）：
     ```bash
     cp silkwarp.config.example.json silkwarp.config.json
     ```
   - 桌面端启动时会按顺序自动读取：`SILKWARP_CONFIG_PATH`、`%APPDATA%/<app>/silkwarp.config.json`、`SilkWarp.exe` 同级目录或仓库根目录下的 `silkwarp.config.json`（也可通过环境变量 `SILKWARP_API_URL` 覆盖，或在登录界面直接手动填写）。
   - 如需在新电脑执行服务端部署或连通性测试，可一并复制本地 **`secrets/silkwarp.env`**（由 `.env.example` 填写生成，已被 `.gitignore` 忽略）。

3. **准备桌面端运行时资源（EasyTier / Moonlight / Apollo）**
   ```powershell
   .\scripts\prepare-desktop-assets.ps1
   ```

4. **安装依赖、构建与本地测试**
   - 后端单元测试（仓库根目录）：
     ```bash
     python -m unittest discover -s server/control-plane/tests -v
     ```
   - 桌面客户端构建与打包：
     ```powershell
     cd apps\desktop
     npm install
     npm run build
     # 如需生成 Windows NSIS 安装包：
     npm run pack:win
     ```

## 邀请团队成员

管理员在桌面端「管理」页新增成员时把初始密码留空，或在成员列表点「邀请码」，会得到一条一次性邀请消息（72 小时内有效，只能使用一次，重新生成后旧的失效）。对方安装 SilkWarp 后在登录页选择「邀请码加入」，粘贴整条消息并设置自己的密码即可登录，不用手填控制中心地址。成员忘记密码时也可以这样重置，已登录的设备不会掉线。

邀请码依赖控制中心的 `/api/invites/*` 接口。旧版服务端需要先更新服务器上的 `server/control-plane/` 代码并重启 `silkwarp-control-plane` 服务；`/api/health` 返回的 `version` 为 `1.1.0` 即为新版。

## 远程交互与低延迟优化

- **悬浮工具气泡**：远控会话默认提供可自由拖动、自动贴边吸附并在闲置后柔和半透明的圆形悬浮工具气泡（支持直接拖放文件上传、展开控制面板，并可随时切回顶部经典悬浮条）。
- **快捷键切换全屏与面板**：默认按 `Ctrl+Alt+F`（或 `Ctrl+Alt+Enter`）可在「窗口 ↔ 无边框全屏」间零中断秒切，也支持在工具面板改为 `Alt+Enter` 或 `Ctrl+Shift+F11`；按 `Ctrl+Alt+B` 可快速呼出/收起工具箱。原生键盘钩子仅在远控或悬浮气泡处于前台时生效，不抢占本机其他软件热键。
- **鼠标防延迟与防漂移**：客户端启动远控时自动关闭本地鼠标加速并注入 Per-Monitor V2 DPI 与 1:1 相对鼠标缩放参数；被控端自动关闭虚拟屏翻倍刷新率队列并优化 QSV/NVENC/AMF 低延迟编码参数；低延迟局域网中继（`<15 ms` UDP）保留无排队直连管线，并支持会话内点击零断流秒切「桌面绝对 / 极速原生」鼠标模式。

## 服务端部署参数配置

### 方式一：一键自建部署（推荐，支持单服务器简化模式）

无需手动填写 `.env` 模板或自行签发证书，在 Linux 服务器运行一体化安装脚本即可自动生成全部随机密钥、配置 Nginx + HTTPS（支持 Let's Encrypt、自签名 SAN 证书、已有证书或仅 HTTP）并支持仅用一台服务器（`--mode single`）：

```bash
sudo bash scripts/install-selfhost.sh --mode single --domain sw.example.com --email ops@example.com --yes
```

详情与双机分离模式说明见 [`docs/self-host-quickstart.md`](docs/self-host-quickstart.md)。

### 方式二：手动配置环境变量分步部署

服务端所有分步部署脚本统一从环境变量或 `/opt/silkwarp/silkwarp.env`（控制中心对应 `/opt/silkwarp/control-plane/control.env`）读取配置：

1. 参考 [`.env.example`](.env.example) 创建 `secrets/silkwarp.env` 并填入实际域名（`SILKWARP_DOMAIN`、`SILKWARP_API_URL`、`SILKWARP_SIGNALING_HOST`、`SILKWARP_RELAY_HOST` 等）、端口、SSL 证书路径与随机密钥。
2. 控制中心后端 `server/control-plane/app.py` 优先读取环境变量，未设置时自动回退读取 `silkwarp.config.json`（或 `SILKWARP_CONFIG_FILE`）。
3. 常用验证：
   ```powershell
   .\scripts\verify-silkwarp.ps1
   ```
