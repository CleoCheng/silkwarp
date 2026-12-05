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

const QUALITY_TIERS: QualityTier[] = [
  { label: '超清 35M', kbps: 35000 },
  { label: '高清 20M', kbps: 20000 },
  { label: '流畅 10M', kbps: 10000 },
  { label: '省流 5M', kbps: 5000 },
];

@Entry
@Component
struct RemoteSessionPage {
  @State hostIp: string = '192.168.1.100';
  @State hostPort: string = '19850';
  @State connected: boolean = false;
  @State statusText: string = '鸿蒙 HarmonyOS NEXT 原生内核 · AVCodec 零拷贝 · OHAudio 48kHz';
  @State metricsText: string = '已连接 · HEVC';
  @State activeBitrate: number = 20000;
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

  private startSession(): void {
    const port = Number.parseInt(this.hostPort, 10) || 19850;
    this.statusText = '正在 1-RTT X25519 加密握手...';
    const rc = SilkWarpNative.connect(this.hostIp.trim(), port, this.activeBitrate);
    if (rc === 0) {
      this.connected = true;
      this.statusText = `已直连 ${this.hostIp}:${port}`;
      this.statsTimer = setInterval(() => {
        const st = SilkWarpNative.getStats();
        const codecName = st.codec === 2 ? 'HEVC' : 'H.264';
        this.metricsText = `${st.rttMs.toFixed(1)} ms · ${codecName} · ${st.rxBitrateMbps.toFixed(1)} Mbps · ${st.width}x${st.height}`;
      }, 500);
    } else {
      this.statusText = `连接失败 (错误码 ${rc})`;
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

    // Direct multi-touch forwarding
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
      // Zero-copy XComponent hardware render canvas bound to OH_VideoDecoder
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
        Column({ space: 14 }) {
          Text('SilkWarp v5 · 鸿蒙原生极速远控')
            .fontSize(22)
            .fontWeight(FontWeight.Bold)
            .fontColor('#F8FAFC')
          Text(this.statusText)
            .fontSize(12)
            .fontColor('#38BDF8')

          Row({ space: 10 }) {
            TextInput({ text: this.hostIp, placeholder: '被控主机 IP (局域网 / Mesh)' })
              .width(240)
              .fontColor('#FFFFFF')
              .backgroundColor('#1E293B')
              .onChange((val: string) => { this.hostIp = val; })
            TextInput({ text: this.hostPort, placeholder: '端口' })
              .width(90)
              .fontColor('#FFFFFF')
              .backgroundColor('#1E293B')
              .onChange((val: string) => { this.hostPort = val; })
            Button('极速直连')
              .backgroundColor('#2563EB')
              .fontColor('#FFFFFF')
              .onClick(() => this.startSession())
          }
        }
        .padding(24)
        .borderRadius(16)
        .backgroundColor('#E6111827')
        .border({ width: 1, color: '#334155' })
        .margin({ top: 120 })
      } else {
        // UU-Remote style dark glass floating session pill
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
