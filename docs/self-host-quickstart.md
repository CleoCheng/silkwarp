# SilkWarp 自建端快速部署指南（单机简化 & 自动配置）

> 面向首次自建 SilkWarp 服务端的用户：使用 [`scripts/install-selfhost.sh`](../scripts/install-selfhost.sh) 与 [`scripts/selfhost_config.py`](../scripts/selfhost_config.py)，可在 5 分钟内自动生成全套随机密钥、申请 HTTPS 证书，并支持**仅用一台服务器**跑通控制中心 + EasyTier 组网枢纽（可选 RustDesk 兜底通道）。

---

## 一、两种部署模式怎么选

| 模式 | 适用场景 | 包含组件 | 优点 |
| :--- | :--- | :--- | :--- |
| **`single`（单服务器简化模式，默认）** | 只有 1 台云服务器或拥有公网端口转发的高带宽主机 | Control Plane + Nginx HTTPS + **EasyTier Mesh Hub**（可选 `hbbs` + `hbbr`） | 无需第 2 台机器，一条命令完成组网与控制面部署 |
| **`split`（双服务器分离模式）** | 1 台固定公网 IP 小带宽 VPS + 1 台高上行家宽/中继节点 | Tier-1 跑 Control Plane + EasyTier RPC 协调 + `hbbs`，并自动生成 `relay.env` 给 Tier-2 中继 | 中继流量不占小带宽 VPS，支持内网 WOL |

> 若仅把桌面端放在内网机器之间 P2P 串流、控制面只走小流量协调，**单台低配 VPS 选 `--mode single` 即可**；仅当 NAT 无法穿透且需要持续高码率中继时，再扩展到 `--mode split`。

---

## 二、常见场景一键命令

### 场景 1：单服务器 + 域名 + 自动申请 Let's Encrypt 免费 HTTPS（推荐）

先将域名（示例 `sw.example.com`）的 `A` / `AAAA` 记录指向服务器公网 IP，确保 **80 / 443** 端口可公网访问后执行：

```bash
git clone https://github.com/CleoCheng/silkwarp.git
cd silkwarp
sudo bash scripts/install-selfhost.sh \
  --mode single \
  --domain sw.example.com \
  --email ops@example.com \
  --yes
```

脚本会自动完成：
1. 随机生成团队网络密钥、协调密钥、WOL Token、Session Secret 与初始管理员密码；
2. 启用系统 BBR 与 16 MB UDP Socket 缓冲区并配置转发；
3. 部署两阶段 Nginx：先通过 `/.well-known/acme-challenge/` 签发 Let's Encrypt 证书，再自动切换为 TLS 1.2/1.3 反代配置并开启 `certbot.timer` 自动续期；
4. 安装与启动 EasyTier 组网枢纽及控制中心服务，并完成健康检查。

### 场景 2：单服务器 + 纯公网 IP（无域名，自动生成自签名 SAN 证书）

```bash
sudo bash scripts/install-selfhost.sh \
  --mode single \
  --public-ip 203.0.113.10 \
  --tls self-signed \
  --yes
```

> 使用自签名证书时，桌面上首次连接控制中心需要信任该自签名证书，或上层自行挂载受信任网关/证书（`--tls existing --ssl-cert ... --ssl-key ...`）。

### 场景 3：同时自带 RustDesk `hbbs` + `hbbr` 兜底通道

在单服务器模式下追加 `--with-rustdesk`，脚本会自动启动 `hbbs` 生成 `id_ed25519` 公私钥，并自动将 `RUSTDESK_PUBLIC_KEY` 回填进 `control.env` 与 `silkwarp.env`：

```bash
sudo bash scripts/install-selfhost.sh \
  --mode single \
  --domain sw.example.com \
  --email ops@example.com \
  --with-rustdesk \
  --yes
```

### 场景 4：双服务器分离模式（Tier-1 信令机 + Tier-2 中继机）

1. 在 **Tier-1（固定公网 IP 机）** 运行：
   ```bash
   sudo bash scripts/install-selfhost.sh \
     --mode split \
     --domain coord.example.com \
     --relay-host relay.example.com \
     --email ops@example.com \
     --yes
   ```
2. 将 Tier-1 自动生成的 `/opt/silkwarp/relay.env`（以及开启 RustDesk 时的 `/opt/silkwarp/rustdesk/id_ed25519*`）复制到 **Tier-2（高带宽中继机）** 的 `/opt/silkwarp/`，并在 Tier-2 执行 [`scripts/deploy-relay-r720.sh`](deploy-relay-r720.sh)（或从开发机用 [`scripts/push-r720-relay.ps1`](push-r720-relay.ps1) 一键推送）。

### 场景 5：仅预览配置，不改动当前系统（`--dry-run`）

在 Windows Git Bash、macOS 或任何装有 Python 3 + Bash 的主机上均可先行预览全部生成的配置：

```bash
bash scripts/install-selfhost.sh \
  --dry-run \
  --mode single \
  --domain sw.example.com \
  --email ops@example.com \
  --yes \
  --output-dir ./silkwarp-selfhost-preview
```

---

## 三、云厂商防火墙 / 安全组放行清单

| 端口 | 协议 | 用途 | 适用条件 |
| :--- | :--- | :--- | :--- |
| `80` | `TCP` | Let's Encrypt HTTP-01 验证 & 自动跳转 HTTPS | 使用默认 HTTP/HTTPS 时必开 |
| `443` | `TCP` | 控制中心 HTTPS API & Web 伴侣端 | 除 `--tls http-only` 外均需放行 |
| `11010` | `TCP + UDP` | EasyTier 节点发现、打洞引导与中继转发 | 始终必开（可用 `--easytier-port` 修改） |
| `21115` | `TCP` | RustDesk NAT 类型探测 | 仅开启 `--with-rustdesk` 或 `split` 时 |
| `21116` | `TCP + UDP` | RustDesk `hbbs` ID/打洞信令 | 仅开启 `--with-rustdesk` 或 `split` 时 |
| `21117` | `TCP` | RustDesk `hbbr` 中继 | 单机且开启 `--with-rustdesk` 时 |
| `21118` | `TCP` | RustDesk WebSocket | 仅开启 `--with-rustdesk` 或 `split` 时 |

若服务器本地启用了 `ufw`，`install-selfhost.sh` 会在部署末尾自动按以上规则放行对应端口。

---

## 四、首次登录与邀请成员

1. 安装完成后，终端会打印控制中心 `API URL`、管理员用户名以及初次生成的管理员密码，同时在 `/opt/silkwarp/silkwarp.config.json` 生成可直接下发给桌面端的外部配置文件。
2. 安装 **SilkWarp 桌面端（`v3.5.0+`）**，填写控制中心地址（或将 `/opt/silkwarp/silkwarp.config.json` 复制到应用旁 / 仓库根目录），使用管理员账号密码登录。
3. 登录成功后打开桌面端 **「管理」** 页新增成员（初始密码留空），复制生成的一次性邀请消息发送给成员；对方在登录页选 **「邀请码加入」** 即可自设密码并自动加入组网。

---

## 五、常用运维与幂等升级

- 重复运行 `install-selfhost.sh` 时，只要 `/opt/silkwarp/control-plane/control.env` 已存在且非占位符，脚本会**自动保留**原有网络密钥、管理员密码、Session Secret 与 RustDesk 公钥，不会导致已上线节点掉线；仅在明确追加 `--rotate-secrets` 时才会轮换。
- 查看服务运行状态与日志：
  ```bash
  systemctl status silkwarp-control-plane silkwarp-easytier-hub nginx
  curl -fsS http://127.0.0.1:18800/api/health
  journalctl -u silkwarp-control-plane -n 50 --no-pager
  ```
- 若国内主机访问 GitHub 较慢，可传 `--github-proxy https://your-mirror.example/` 或预先将 EasyTier / RustDesk 压缩包放入 `/opt/silkwarp/downloads/`。
