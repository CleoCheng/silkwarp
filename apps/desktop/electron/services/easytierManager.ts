import { app } from "electron";
import { ChildProcess, execFile, spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { promisify } from "node:util";
import type { BootstrapConfig, EasyTierStatus, PeerStatus } from "../types";
import {
  type EasyTierTransportMode,
  hasConnectedRemotePeer,
  renderEasyTierConfig,
  selectEasyTierPeers,
} from "./easytierConfig";
import { type EasyTierNodeDiagnostics, parseEasyTierNodeInfo } from "./networkDiagnostics";
import { PRIORITY_ABOVE_NORMAL, raiseProcessPriority } from "./processPriority";
import {
  BOOT_TUNNEL_BIN_DIR,
  BOOT_TUNNEL_CONFIG_PATH,
  BOOT_TUNNEL_PROGRAM_DATA_DIR,
} from "./hostMaintenance";

export { type EasyTierTransportMode, hasConnectedRemotePeer, renderEasyTierConfig, selectEasyTierPeers };

const execFileAsync = promisify(execFile);

const EASYTIER_BIN_FILES = ["easytier-core.exe", "easytier-cli.exe", "wintun.dll", "Packet.dll"] as const;

export function resolveEasyTierDir(): string {
  const candidates = [
    path.join(process.resourcesPath || "", "easytier"),
    path.resolve(__dirname, "../../resources/easytier"),
    path.resolve(process.cwd(), "resources/easytier"),
    BOOT_TUNNEL_BIN_DIR,
  ];
  for (const dir of candidates) {
    if (dir && fs.existsSync(path.join(dir, "easytier-core.exe"))) {
      return dir;
    }
  }
  return candidates[0];
}

export function ensureProgramDataEasyTierBinaries(sourceDir = resolveEasyTierDir()): string {
  if (process.platform !== "win32") return sourceDir;
  fs.mkdirSync(BOOT_TUNNEL_BIN_DIR, { recursive: true });
  const normalizedSrc = path.resolve(sourceDir).toLowerCase();
  const normalizedDst = path.resolve(BOOT_TUNNEL_BIN_DIR).toLowerCase();
  if (normalizedSrc === normalizedDst) {
    return BOOT_TUNNEL_BIN_DIR;
  }

  for (const fileName of EASYTIER_BIN_FILES) {
    const src = path.join(sourceDir, fileName);
    const dst = path.join(BOOT_TUNNEL_BIN_DIR, fileName);
    if (!fs.existsSync(src)) continue;
    try {
      const srcSize = fs.statSync(src).size;
      if (fs.existsSync(dst) && fs.statSync(dst).size === srcSize) continue;
      fs.copyFileSync(src, dst);
    } catch {
      // Skip locked files if an active boot service is currently using them
    }
  }
  return BOOT_TUNNEL_BIN_DIR;
}

export class EasyTierManager {
  private proc: ChildProcess | null = null;
  private lastConfigContent = "";
  private lastMachineConfigContent = "";
  private machineConfigChanged = false;
  private userConfigChanged = false;
  private transportMode: EasyTierTransportMode = "udp_only";
  private antiUdpQos = false;
  private tcpFallbackAttempted = false;
  private tcpFallbackEnteredAt = 0;
  private udpRecoveryAttempted = false;
  private lastBootstrapCfg: BootstrapConfig | null = null;
  private lastElevated = false;
  private intentionallyStopped = false;
  private crashRestartAttempts = 0;
  private crashRestartTimer: NodeJS.Timeout | null = null;
  private status: EasyTierStatus = {
    running: false,
    externalService: false,
    needsElevation: false,
    meshIp: "",
    peers: [],
    error: "",
    antiUdpQos: false,
  };

  setAntiUdpQosPreference(enabled: boolean): void {
    const next = Boolean(enabled);
    if (this.antiUdpQos === next) return;
    this.antiUdpQos = next;
    this.status.antiUdpQos = next;
    this.transportMode = next ? "tcp_relay" : "udp_only";
    this.tcpFallbackAttempted = false;
    this.tcpFallbackEnteredAt = 0;
    this.udpRecoveryAttempted = false;
    this.lastConfigContent = "";
    this.lastMachineConfigContent = "";
    this.userConfigChanged = true;
  }

  getAntiUdpQos(): boolean {
    return this.antiUdpQos;
  }

  getStatus(): EasyTierStatus {
    return { ...this.status, antiUdpQos: this.antiUdpQos };
  }

  consumeMachineConfigChanged(): boolean {
    const changed = this.machineConfigChanged;
    this.machineConfigChanged = false;
    return changed;
  }

  private getConfigPath(): string {
    return path.join(app.getPath("userData"), "easytier.toml");
  }

  writeConfig(cfg: BootstrapConfig): string {
    const p = this.getConfigPath();
    const etDir = path.dirname(p);
    fs.mkdirSync(etDir, { recursive: true });
    const content = renderEasyTierConfig(cfg, os.hostname(), this.transportMode);
    if (!this.lastConfigContent && fs.existsSync(p)) {
      this.lastConfigContent = fs.readFileSync(p, "utf-8");
    }
    if (content !== this.lastConfigContent || !fs.existsSync(p)) {
      fs.writeFileSync(p, content, { encoding: "utf-8", mode: 0o600 });
      this.lastConfigContent = content;
      this.userConfigChanged = true;
    }
    return p;
  }

  syncMachineConfig(cfg: BootstrapConfig): { path: string; changed: boolean } {
    if (process.platform !== "win32") {
      return { path: BOOT_TUNNEL_CONFIG_PATH, changed: false };
    }
    try {
      fs.mkdirSync(BOOT_TUNNEL_PROGRAM_DATA_DIR, { recursive: true });
      const machineMode: EasyTierTransportMode = this.antiUdpQos ? "tcp_relay" : "udp_only";
      const content = renderEasyTierConfig(cfg, os.hostname(), machineMode);
      if (!this.lastMachineConfigContent && fs.existsSync(BOOT_TUNNEL_CONFIG_PATH)) {
        this.lastMachineConfigContent = fs.readFileSync(BOOT_TUNNEL_CONFIG_PATH, "utf-8");
      }
      if (content !== this.lastMachineConfigContent || !fs.existsSync(BOOT_TUNNEL_CONFIG_PATH)) {
        fs.writeFileSync(BOOT_TUNNEL_CONFIG_PATH, content, { encoding: "utf-8", mode: 0o600 });
        this.lastMachineConfigContent = content;
        this.machineConfigChanged = true;
        return { path: BOOT_TUNNEL_CONFIG_PATH, changed: true };
      }
    } catch {
      // Ignore permission errors when running unelevated
    }
    return { path: BOOT_TUNNEL_CONFIG_PATH, changed: false };
  }

  private async probePeersRpc(): Promise<PeerStatus[] | null> {
    const cli = path.join(resolveEasyTierDir(), "easytier-cli.exe");
    if (!fs.existsSync(cli)) return null;
    try {
      const { stdout } = await execFileAsync(cli, ["-p", "127.0.0.1:15888", "-o", "json", "peer"], {
        timeout: 2500,
        windowsHide: true,
      });
      const parsed = JSON.parse(stdout.trim() || "[]");
      const list = Array.isArray(parsed) ? parsed : [];
      const peers: PeerStatus[] = list.map((item: Record<string, unknown>) => {
        const latNum = parseFloat(String(item.lat_ms ?? ""));
        return {
          ipv4: String(item.ipv4 || "").split("/")[0],
          hostname: String(item.hostname || ""),
          cost: String(item.cost || ""),
          latencyMs: Number.isFinite(latNum) ? latNum : null,
          loss: String(item.loss_rate || "-"),
          rx: String(item.rx_bytes || "-"),
          tx: String(item.tx_bytes || "-"),
          tunnel: String(item.tunnel_proto || "-"),
          nat: String(item.nat_type || "-"),
        };
      });
      this.status.peers = peers;
      this.status.running = true;
      return peers;
    } catch {
      return null;
    }
  }

  private killChildOnly(): void {
    if (this.proc) {
      const child = this.proc;
      this.proc = null;
      try {
        child.kill();
      } catch {
        // ignore
      }
    }
  }

  private spawnManagedCore(core: string, dir: string, cfgPath: string): ChildProcess {
    const child = spawn(
      core,
      ["-c", cfgPath, "--rpc-portal", "127.0.0.1:15888", "--rpc-portal-whitelist", "127.0.0.1,127.0.0.0/8,::1/128"],
      { cwd: dir, windowsHide: true, stdio: ["ignore", "pipe", "pipe"] },
    );
    this.proc = child;
    // Every stream packet passes through easytier-core; keep it ahead of
    // normal-priority work on busy machines.
    raiseProcessPriority(child.pid, PRIORITY_ABOVE_NORMAL);
    child.stdout?.on("error", () => {});
    child.stderr?.on("error", () => {});
    child.stdout?.resume();

    child.stderr?.on("data", (chunk: Buffer) => {
      const msg = chunk.toString("utf-8").trim();
      if (msg.toLowerCase().includes("access is denied") || msg.includes("拒绝访问")) {
        this.status.needsElevation = true;
        this.status.error = "EasyTier 创建 Wintun 虚拟网卡权限不足，请点击“以管理员权限重启”。";
      }
    });

    child.on("exit", (code) => {
      if (this.proc !== child) return;
      this.proc = null;
      this.status.running = false;
      if (code && code !== 0 && !this.status.error) {
        this.status.error = `EasyTier 进程退出 (code=${code})`;
      }
      if (!this.intentionallyStopped && this.lastBootstrapCfg && this.lastElevated && this.crashRestartAttempts < 3) {
        const attempt = ++this.crashRestartAttempts;
        const delayMs = 2000 * attempt;
        this.crashRestartTimer = setTimeout(() => {
          this.crashRestartTimer = null;
          if (!this.intentionallyStopped && this.lastBootstrapCfg && this.lastElevated) {
            void this.ensureStarted(this.lastBootstrapCfg, this.lastElevated);
          }
        }, delayMs);
        this.crashRestartTimer.unref?.();
      }
    });
    return child;
  }

  async ensureStarted(cfg: BootstrapConfig, isElevated: boolean): Promise<EasyTierStatus> {
    this.lastBootstrapCfg = cfg;
    this.lastElevated = isElevated;
    this.intentionallyStopped = false;
    if (this.crashRestartTimer) {
      clearTimeout(this.crashRestartTimer);
      this.crashRestartTimer = null;
    }

    this.status.meshIp = cfg.mesh_ip;
    let cfgPath = this.writeConfig(cfg);
    const configChanged = this.userConfigChanged;
    this.userConfigChanged = false;

    if (isElevated && (fs.existsSync(BOOT_TUNNEL_PROGRAM_DATA_DIR) || fs.existsSync(BOOT_TUNNEL_CONFIG_PATH))) {
      this.syncMachineConfig(cfg);
    }

    if (this.proc && configChanged) {
      this.killChildOnly();
      await new Promise((r) => setTimeout(r, 300));
    } else {
      const livePeers = await this.probePeersRpc();
      if (livePeers !== null) {
        if (
          !this.proc &&
          configChanged &&
          isElevated &&
          process.platform === "win32" &&
          !fs.existsSync(BOOT_TUNNEL_CONFIG_PATH)
        ) {
          // Kill orphaned external process running stale TCP/latency_first config so upgraded pure-UDP takes effect immediately
          await execFileAsync("taskkill", ["/F", "/IM", "easytier-core.exe"], {
            timeout: 4000,
            windowsHide: true,
          }).catch(() => {});
          await new Promise((r) => setTimeout(r, 300));
        } else {
          this.crashRestartAttempts = 0;
          this.status.running = true;
          this.status.externalService = !this.proc;
          this.status.needsElevation = false;
          this.status.error = "";
          return this.status;
        }
      }
    }

    if (!isElevated) {
      this.status.running = false;
      this.status.needsElevation = true;
      this.status.error = "创建虚拟网卡需要管理员权限（或安装系统开机自启服务）。";
      return this.status;
    }

    const dir = resolveEasyTierDir();
    const core = path.join(dir, "easytier-core.exe");
    if (!fs.existsSync(core)) {
      this.status.running = false;
      this.status.error = `未找到内核文件: ${core}`;
      return this.status;
    }

    this.killChildOnly();
    this.status.needsElevation = false;
    this.status.error = "";

    this.spawnManagedCore(core, dir, cfgPath);

    await new Promise((r) => setTimeout(r, 1500));
    let startedPeers = await this.probePeersRpc();

    const hasTcpFallback = cfg.easytier.peers.some((u) => u.trim().toLowerCase().startsWith("tcp://"));
    if (
      this.proc &&
      this.transportMode === "udp_only" &&
      !this.tcpFallbackAttempted &&
      hasTcpFallback &&
      !hasConnectedRemotePeer(startedPeers ?? [])
    ) {
      await new Promise((r) => setTimeout(r, 2000));
      startedPeers = await this.probePeersRpc();
      if (this.proc && !hasConnectedRemotePeer(startedPeers ?? [])) {
        this.transportMode = "udp_and_tcp";
        this.tcpFallbackAttempted = true;
        this.tcpFallbackEnteredAt = Date.now();
        this.udpRecoveryAttempted = false;
        cfgPath = this.writeConfig(cfg);
        this.userConfigChanged = false;
        this.killChildOnly();
        await new Promise((r) => setTimeout(r, 300));
        this.spawnManagedCore(core, dir, cfgPath);
        await new Promise((r) => setTimeout(r, 1400));
        startedPeers = await this.probePeersRpc();
      }
    }

    if (startedPeers !== null) {
      this.crashRestartAttempts = 0;
    }
    this.status.running = startedPeers !== null || Boolean(this.proc);
    return this.status;
  }

  async applyAntiUdpQos(
    enabled: boolean,
    cfg: BootstrapConfig,
    isElevated: boolean,
  ): Promise<EasyTierStatus> {
    this.setAntiUdpQosPreference(enabled);
    this.killChildOnly();
    return this.ensureStarted(cfg, isElevated);
  }

  async reconnectUdp(cfg: BootstrapConfig, isElevated: boolean): Promise<EasyTierStatus> {
    this.antiUdpQos = false;
    this.status.antiUdpQos = false;
    this.transportMode = "udp_only";
    this.tcpFallbackAttempted = false;
    this.tcpFallbackEnteredAt = 0;
    this.udpRecoveryAttempted = false;
    this.lastConfigContent = "";
    this.userConfigChanged = true;
    this.killChildOnly();
    return this.ensureStarted(cfg, isElevated);
  }

  /**
   * If startup briefly fell back to `udp_and_tcp` (e.g. during wake-from-sleep
   * before Wi-Fi/NIC stabilized), retry pure-UDP once after 5 minutes while no
   * stream is active so the node does not stay permanently stuck in TCP mode.
   */
  async maybeRecoverUdpFromTcp(cfg: BootstrapConfig, isElevated: boolean): Promise<boolean> {
    if (
      this.antiUdpQos ||
      this.transportMode !== "udp_and_tcp" ||
      this.udpRecoveryAttempted ||
      !isElevated ||
      !this.proc ||
      this.tcpFallbackEnteredAt <= 0 ||
      Date.now() - this.tcpFallbackEnteredAt < 5 * 60_000
    ) {
      return false;
    }
    this.udpRecoveryAttempted = true;
    await this.reconnectUdp(cfg, isElevated);
    return (this.transportMode as EasyTierTransportMode) === "udp_only";
  }

  async refreshPeers(): Promise<PeerStatus[]> {
    return (await this.probePeersRpc()) ?? [];
  }

  async probeNodeDiagnostics(): Promise<EasyTierNodeDiagnostics | null> {
    const cli = path.join(resolveEasyTierDir(), "easytier-cli.exe");
    if (!fs.existsSync(cli)) return null;
    try {
      const { stdout } = await execFileAsync(cli, ["-p", "127.0.0.1:15888", "-o", "json", "node"], {
        timeout: 2500,
        windowsHide: true,
      });
      return parseEasyTierNodeInfo(stdout);
    } catch {
      return null;
    }
  }

  stop(): void {
    this.intentionallyStopped = true;
    this.crashRestartAttempts = 0;
    this.transportMode = "udp_only";
    this.tcpFallbackAttempted = false;
    if (this.crashRestartTimer) {
      clearTimeout(this.crashRestartTimer);
      this.crashRestartTimer = null;
    }
    this.killChildOnly();
    this.status.running = false;
  }
}
