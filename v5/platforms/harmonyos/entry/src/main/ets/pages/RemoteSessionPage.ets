import http from '@ohos.net.http';
import {
  SilkWarpNative,
  SW_ACTION_NEXT_MONITOR,
  SW_ACTION_SHOW_DESKTOP,
  SW_TOUCH_CANCEL,
  SW_TOUCH_DOWN,
  SW_TOUCH_MOVE,
  SW_TOUCH_UP,
} from '../native/SilkWarpNative';

interface QualityTier {
  label: string;
  kbps: number;
}

interface OhosDevice {
  id: string;
  name: string;
  os: string;
  mesh_ip: string;
  online: boolean;
}

const QUALITY_TIERS: QualityTier[] = [
  { label: '超清 35M', kbps: 35000 },
  { label: '高清 20M', kbps: 20000 },
  { label: '流畅 10M', kbps: 10000 },
  { label: '省流 5M', kbps: 5000 },
];

@Entry
@Component
struct RemoteSessionPage {
  @State apiUrl: string = '';
  @State username: string = 'admin';
  @State password: string = '';
  @State loggedIn: boolean = false;
  @State relayCsv: string = '';
  @State networkSecret: string = '';
  @State devices: OhosDevice[] = [];

  @State hostIp: string = '192.168.1.100';
  @State hostPort: string = '19850';
  @State connected: boolean = false;
  @State statusText: string = '鸿蒙 HarmonyOS NEXT 公网原生远控 · AVCodec 零拷贝 · OHAudio 48kHz';
  @State metricsText: string = '已连接 · HEVC';
  @State activeBitrate: number = 16000;
  @State trackpadMode: boolean = true;
  @State hostMuted: boolean = false;
  @State toolbarExpanded: boolean = true;

  private canvasW: number = 1;
  private canvasH: number = 1;
  private lastTouchX: number = 0;
  private lastTouchY: number = 0;
  private downTimestamp: number = 0;
  private statsTimer: number = -1;

  aboutToDisappear(): void {
    this.stopSession();
  }

  private async loginAndLoadDevices(): Promise<void> {
    const base = this.apiUrl.trim().replace(/\/+$/, '');
    if (!base.startsWith('http://') && !base.startsWith('https://')) {
      this.statusText = '请输入有效的公网控制中心地址 (https://...)';
      return;
    }
    this.statusText = '正在登录控制中心并拉取公网中继节点...';
    const client = http.createHttp();
    try {
      const loginResp = await client.request(`${base}/api/auth/login`, {
        method: http.RequestMethod.POST,
        header: { 'Content-Type': 'application/json' },
        extraData: JSON.stringify({
          username: this.username.trim(),
          password: this.password,
          device_id: 'sw5-harmonyos-node',
        }),
      });
      const loginObj = JSON.parse(String(loginResp.result || '{}')) as Record<string, Object>;
      const token = String(loginObj['token'] || '');
      if (!token) {
        this.statusText = `登录失败：${String(loginObj['error'] || loginResp.responseCode)}`;
        return;
      }

      const bsResp = await client.request(
        `${base}/api/bootstrap/config?device_id=sw5-harmonyos-node&name=HarmonyOS-SilkWarp&os=harmonyos`,
        {
          method: http.RequestMethod.GET,
          header: { Authorization: `Bearer ${token}` },
        }
      );
      const bs = JSON.parse(String(bsResp.result || '{}')) as Record<string, Object>;
      const et = (bs['easytier'] || {}) as Record<string, Object>;
      this.networkSecret = String(et['network_secret'] || '');
      const rawPeers = (et['peers'] || []) as string[];
      const relays: string[] = [];
      for (let i = 0; i < rawPeers.length; i++) {
        const m = rawPeers[i].match(/^[a-z]+:\/\/([^:/]+)/i);
        if (m && m[1]) {
          const ep = `${m[1]}:19851`;
          if (!relays.includes(ep)) relays.push(ep);
        }
      }
      const apiHost = base.match(/^https?:\/\/([^:/]+)/i);
      if (apiHost && apiHost[1]) {
        const ep = `${apiHost[1]}:19851`;
        if (!relays.includes(ep)) relays.push(ep);
      }
      this.relayCsv = relays.join(',');

      const devResp = await client.request(`${base}/api/devices`, {
        method: http.RequestMethod.GET,
        header: { Authorization: `Bearer ${token}` },
      });
      const devData = JSON.parse(String(devResp.result || '{}')) as Record<string, Object>;
      const list = (devData['devices'] || []) as OhosDevice[];
      this.devices = list.sort((a, b) => Number(b.online) - Number(a.online));
      this.loggedIn = true;
      this.statusText = `登录成功 · 发现 ${this.devices.length} 台设备 · ${relays.length} 个公网中继就绪`;
    } catch (e) {
      this.statusText = `网络请求失败：${String(e)}`;
    } finally {
      client.destroy();
    }
  }

  private startPublicSession(dev: OhosDevice): void {
    this.statusText = `正在通过公网 P2P / 零知识高速中继连接 ${dev.name}...`;
    const rc = SilkWarpNative.connectPublic(
      dev.mesh_ip || '',
      this.relayCsv,
      dev.id,
      this.networkSecret,
      this.activeBitrate
    );
    this.onConnectResult(rc, dev.name);
  }

  private startDirectSession(): void {
    const port = Number.parseInt(this.hostPort, 10) || 19850;
    this.statusText = '正在 1-RTT X25519 加密握手...';
    const rc = SilkWarpNative.connect(this.hostIp.trim(), port, this.activeBitrate);
    this.onConnectResult(rc, `${this.hostIp}:${port}`);
  }

  private onConnectResult(rc: number, label: string): void {
    if (rc === 0) {
      this.connected = true;
      this.statusText = `已连接 ${label}`;
      this.statsTimer = setInterval(() => {
        const st = SilkWarpNative.getStats();
        const codecName = st.codec === 2 ? 'HEVC' : 'H.264';
        const routeName = st.routeMode === 2 ? '公网中继' : (st.routeMode === 1 ? '公网P2P' : '直连');
        this.metricsText = `${routeName} · ${st.rttMs.toFixed(1)} ms · ${codecName} · ${st.rxBitrateMbps.toFixed(1)} Mbps · ${st.width}x${st.height}`;
      }, 500);
    } else {
      this.statusText = `连接失败 (错误码 ${rc})：请确认目标主机已开启 v5 受控`;
    }
  }

  private stopSession(): void {
    if (this.statsTimer >= 0) {
      clearInterval(this.statsTimer);
      this.statsTimer = -1;
    }
    SilkWarpNative.disconnect();
    this.connected = false;
    this.statusText = '已断开远程会话';
  }

  private handleCanvasTouch(event: TouchEvent): void {
    if (!this.connected || event.touches.length === 0) return;
    const t = event.touches[0];

    if (this.trackpadMode) {
      if (event.type === TouchType.Down) {
        this.lastTouchX = t.x;
        this.lastTouchY = t.y;
        this.downTimestamp = Date.now();
      } else if (event.type === TouchType.Move) {
        const dx = Math.round((t.x - this.lastTouchX) * 1.4);
        const dy = Math.round((t.y - this.lastTouchY) * 1.4);
        this.lastTouchX = t.x;
        this.lastTouchY = t.y;
        if (dx !== 0 || dy !== 0) {
          SilkWarpNative.sendMouseRel(dx, dy);
        }
      } else if (event.type === TouchType.Up) {
        if (Date.now() - this.downTimestamp < 240) {
          SilkWarpNative.sendMouseClick(event.touches.length >= 2 ? 1 : 0);
        }
      }
      return;
    }

    let phase = SW_TOUCH_MOVE;
    if (event.type === TouchType.Down) phase = SW_TOUCH_DOWN;
    else if (event.type === TouchType.Up) phase = SW_TOUCH_UP;
    else if (event.type === TouchType.Cancel) phase = SW_TOUCH_CANCEL;

    for (let i = 0; i < event.touches.length; i++) {
      const p = event.touches[i];
      const nx = Math.max(0, Math.min(65535, Math.round((p.x / this.canvasW) * 65535)));
      const ny = Math.max(0, Math.min(65535, Math.round((p.y / this.canvasH) * 65535)));
      SilkWarpNative.sendTouch(p.id & 0xFF, phase, nx, ny, 65535);
    }
  }

  build() {
    Stack({ alignContent: Alignment.Top }) {
      XComponent({
        id: 'silkwarp_remote_surface',
        type: XComponentType.SURFACE,
        libraryname: 'silkwarp_napi',
      })
        .width('100%')
        .height('100%')
        .backgroundColor('#090E1A')
        .onAreaChange((_oldArea, newArea) => {
          this.canvasW = Math.max(1, Number(newArea.width));
          this.canvasH = Math.max(1, Number(newArea.height));
        })
        .onTouch((event: TouchEvent) => this.handleCanvasTouch(event))

      if (!this.connected) {
        Column({ space: 12 }) {
          Text('SilkWarp v5 · 鸿蒙公网极速远控')
            .fontSize(22)
            .fontWeight(FontWeight.Bold)
            .fontColor('#F8FAFC')
          Text(this.statusText)
            .fontSize(12)
            .fontColor('#38BDF8')

          if (!this.loggedIn) {
            TextInput({ text: this.apiUrl, placeholder: '公网控制中心地址 (https://your-server.example.com/silkwarp)' })
              .width(460)
              .fontColor('#FFFFFF')
              .backgroundColor('#1E293B')
              .onChange((v: string) => { this.apiUrl = v; })
            Row({ space: 8 }) {
              TextInput({ text: this.username, placeholder: '账号' })
                .width(160)
                .fontColor('#FFFFFF')
                .backgroundColor('#1E293B')
                .onChange((v: string) => { this.username = v; })
              TextInput({ text: this.password, placeholder: '密码' })
                .type(InputType.Password)
                .width(180)
                .fontColor('#FFFFFF')
                .backgroundColor('#1E293B')
                .onChange((v: string) => { this.password = v; })
              Button('登录控制中心')
                .backgroundColor('#2563EB')
                .fontColor('#FFFFFF')
                .onClick(() => { this.loginAndLoadDevices(); })
            }
          } else {
            Column({ space: 8 }) {
              ForEach(this.devices, (dev: OhosDevice) => {
                Row({ space: 10 }) {
                  Text(`${dev.online ? '🟢' : '⚫'} ${dev.name} (${dev.os})`)
                    .fontColor('#F8FAFC')
                    .fontSize(14)
                  Blank()
                  Button(dev.online ? '公网秒连' : '离线')
                    .enabled(dev.online)
                    .backgroundColor(dev.online ? '#0F766E' : '#334155')
                    .onClick(() => this.startPublicSession(dev))
                }
                .width(460)
                .padding(10)
                .borderRadius(10)
                .backgroundColor('#1E293B')
              })
            }
          }

          Row({ space: 8 }) {
            TextInput({ text: this.hostIp, placeholder: '或局域网 IP 直连' })
              .width(220)
              .fontColor('#FFFFFF')
              .backgroundColor('#1E293B')
              .onChange((val: string) => { this.hostIp = val; })
            TextInput({ text: this.hostPort, placeholder: '端口' })
              .width(80)
              .fontColor('#FFFFFF')
              .backgroundColor('#1E293B')
              .onChange((val: string) => { this.hostPort = val; })
            Button('IP 直连')
              .backgroundColor('#334155')
              .fontColor('#FFFFFF')
              .onClick(() => this.startDirectSession())
          }
        }
        .padding(24)
        .borderRadius(16)
        .backgroundColor('#E6111827')
        .border({ width: 1, color: '#334155' })
        .margin({ top: 64 })
      } else {
        Row({ space: 8 }) {
          Text(this.metricsText)
            .fontSize(12)
            .fontColor('#E2E8F0')

          if (this.toolbarExpanded) {
            ForEach(QUALITY_TIERS, (tier: QualityTier) => {
              Button(tier.label)
                .fontSize(11)
                .height(28)
                .backgroundColor(this.activeBitrate === tier.kbps ? '#2563EB' : '#1E293B')
                .fontColor('#FFFFFF')
                .onClick(() => {
                  this.activeBitrate = tier.kbps;
                  SilkWarpNative.setBitrateLive(tier.kbps, false);
                })
            })

            Button(this.trackpadMode ? '触控板' : '直触')
              .fontSize(11)
              .height(28)
              .backgroundColor('#1E293B')
              .fontColor('#38BDF8')
              .onClick(() => { this.trackpadMode = !this.trackpadMode; })

            Button('切屏')
              .fontSize(11)
              .height(28)
              .backgroundColor('#1E293B')
              .onClick(() => { SilkWarpNative.sendSystemAction(SW_ACTION_NEXT_MONITOR); })

            Button(this.hostMuted ? '取消静音' : '静音主机')
              .fontSize(11)
              .height(28)
              .backgroundColor('#1E293B')
              .onClick(() => {
                this.hostMuted = !this.hostMuted;
                SilkWarpNative.setHostMute(this.hostMuted);
              })

            Button('桌面')
              .fontSize(11)
              .height(28)
              .backgroundColor('#1E293B')
              .onClick(() => { SilkWarpNative.sendSystemAction(SW_ACTION_SHOW_DESKTOP); })

            Button('断开')
              .fontSize(11)
              .height(28)
              .backgroundColor('#DC2626')
              .onClick(() => this.stopSession())
          }

          Button(this.toolbarExpanded ? '收起' : '工具')
            .fontSize(11)
            .height(28)
            .backgroundColor('#334155')
            .onClick(() => { this.toolbarExpanded = !this.toolbarExpanded; })
        }
        .padding({ left: 14, right: 14, top: 8, bottom: 8 })
        .borderRadius(28)
        .backgroundColor('#D90F172A')
        .border({ width: 1, color: '#334155' })
        .margin({ top: 14 })
      }
    }
    .width('100%')
    .height('100%')
    .backgroundColor('#090E1A')
  }
}
