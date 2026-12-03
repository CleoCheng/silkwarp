"use strict";

const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

/**
 * Strips all pre-existing `RT_GROUP_ICON` (14) and `RT_ICON` (3) resources
 * (including named groups like Qt's `IDI_ICON1` inside `Moonlight.exe`) before
 * `rcedit --set-icon` writes SilkWarp's multi-resolution icon at group `#1`.
 *
 * Without this step, Windows Explorer / Taskbar / `ExtractAssociatedIcon`
 * continues reading Moonlight's original `IDI_ICON1` grey icon instead of `#1`.
 */
function stripExistingIconsWin32(exePath) {
  const escaped = exePath.replace(/'/g, "''");
  const script = `
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;

public class SilkWarpPeIconCleaner {
  private delegate bool EnumResNameProc(IntPtr hModule, IntPtr lpszType, IntPtr lpszName, IntPtr lParam);
  private delegate bool EnumResLangProc(IntPtr hModule, IntPtr lpszType, IntPtr lpszName, ushort wIDLanguage, IntPtr lParam);

  [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
  private static extern IntPtr LoadLibraryExW(string lpFileName, IntPtr hFile, uint dwFlags);
  [DllImport("kernel32.dll", SetLastError = true)]
  private static extern bool FreeLibrary(IntPtr hModule);
  [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
  private static extern bool EnumResourceNamesW(IntPtr hModule, IntPtr lpszType, EnumResNameProc lpEnumFunc, IntPtr lParam);
  [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
  private static extern bool EnumResourceLanguagesW(IntPtr hModule, IntPtr lpszType, IntPtr lpszName, EnumResLangProc lpEnumFunc, IntPtr lParam);
  [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
  private static extern IntPtr BeginUpdateResourceW(string pFileName, bool bDeleteExistingResources);
  [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
  private static extern bool UpdateResourceW(IntPtr hUpdate, IntPtr lpType, IntPtr lpName, ushort wLanguage, IntPtr lpData, uint cbData);
  [DllImport("kernel32.dll", SetLastError = true)]
  private static extern bool EndUpdateResourceW(IntPtr hUpdate, bool fDiscard);

  public static int Strip(string path) {
    var items = new List<Tuple<IntPtr, string, ushort, IntPtr>>();
    IntPtr hMod = LoadLibraryExW(path, IntPtr.Zero, 0x00000002u);
    if (hMod == IntPtr.Zero) return -1;
    try {
      foreach (int resType in new int[] { 14, 3 }) {
        IntPtr tPtr = (IntPtr)resType;
        EnumResourceNamesW(hMod, tPtr, (h, t, name, lp) => {
          string strName = (((long)name >> 16) == 0) ? null : Marshal.PtrToStringUni(name);
          IntPtr idVal = strName == null ? name : IntPtr.Zero;
          EnumResourceLanguagesW(hMod, tPtr, name, (h2, t2, n2, lang, lp2) => {
            items.Add(Tuple.Create(tPtr, strName, lang, idVal));
            return true;
          }, IntPtr.Zero);
          return true;
        }, IntPtr.Zero);
      }
    } finally {
      FreeLibrary(hMod);
    }
    if (items.Count == 0) return 0;
    IntPtr hUpd = BeginUpdateResourceW(path, false);
    if (hUpd == IntPtr.Zero) return -2;
    int removed = 0;
    try {
      foreach (var item in items) {
        IntPtr namePtr = item.Item2 != null ? Marshal.StringToHGlobalUni(item.Item2) : item.Item4;
        try {
          if (UpdateResourceW(hUpd, item.Item1, namePtr, item.Item3, IntPtr.Zero, 0)) removed++;
        } finally {
          if (item.Item2 != null) Marshal.FreeHGlobal(namePtr);
        }
      }
      if (!EndUpdateResourceW(hUpd, false)) return -3;
    } catch {
      EndUpdateResourceW(hUpd, true);
      return -4;
    }
    return removed;
  }
}
"@
$n = [SilkWarpPeIconCleaner]::Strip('${escaped}')
if ($n -lt 0) { throw "StripIconResources failed with code $n" }
Write-Output $n
`;
  const out = execFileSync(
    "powershell",
    ["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", script],
    { encoding: "utf8", windowsHide: true, timeout: 30_000 },
  );
  return Number.parseInt(out.trim(), 10) || 0;
}

const SILKWARP_EMBEDDED_SVG =
  '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256">' +
  "<defs>" +
  '<linearGradient id="a" x1="0" y1="0" x2="1" y2="1">' +
  '<stop offset="0" stop-color="#132444"/>' +
  '<stop offset="1" stop-color="#080e1c"/>' +
  "</linearGradient>" +
  '<linearGradient id="b" x1="0" y1="0" x2="1" y2="0">' +
  '<stop offset="0" stop-color="#29c5ff"/>' +
  '<stop offset="1" stop-color="#6ee7ff"/>' +
  "</linearGradient>" +
  '<linearGradient id="c" x1="0" y1="0" x2="1" y2="0">' +
  '<stop offset="0" stop-color="#3b82f6"/>' +
  '<stop offset="1" stop-color="#5eead4"/>' +
  "</linearGradient>" +
  "</defs>" +
  '<rect x="10" y="10" width="236" height="236" rx="56" fill="url(#a)" stroke="#2c4d84" stroke-width="6"/>' +
  '<path d="M56 76C108 76 144 134 200 134V162C140 162 104 104 56 104Z" fill="url(#b)"/>' +
  '<path d="M56 120C104 148 140 198 200 164V188C138 222 100 170 56 144Z" fill="url(#c)"/>' +
  "</svg>";

/**
 * Replaces Moonlight's Qt QRC `:/res/moonlight.svg` white-circle icon in-place
 * with SilkWarp's vector logo (padded to the exact big-endian uint32 QRC slot
 * length). Because Moonlight calls `SDL_SetWindowIcon` and `QWindow::setIcon`
 * using `:/res/moonlight.svg`, patching it guarantees every stream window title
 * bar (`ICON_SMALL`), taskbar entry, and dialog uses SilkWarp's native
 * in-process HICON at every Windows DPI scale.
 */
function patchMoonlightEmbeddedSvg(exePath) {
  const buf = fs.readFileSync(exePath);
  const replacement = Buffer.from(SILKWARP_EMBEDDED_SVG, "utf8");
  if (buf.indexOf(replacement) >= 0) {
    return { status: "already_patched", slotBytes: replacement.length };
  }

  const marker = Buffer.from(
    '<!-- Generator: Gravit.io --><svg xmlns="http://www.w3.org/2000/svg"',
    "utf8",
  );
  const markerPos = buf.indexOf(marker);
  if (markerPos < 0) {
    return { status: "marker_not_found", slotBytes: 0 };
  }

  const searchFrom = Math.max(4, markerPos - 80);
  const xmlPos = buf.indexOf(Buffer.from("<?xml", "utf8"), searchFrom);
  const start = xmlPos >= searchFrom && xmlPos < markerPos ? xmlPos : markerPos;
  const endTag = Buffer.from("</svg>", "utf8");
  const endPos = buf.indexOf(endTag, markerPos);
  if (endPos < 0) {
    throw new Error("Malformed moonlight.svg QRC entry: missing </svg>");
  }
  const end = endPos + endTag.length;
  const slotLen = end - start;
  const qrcDeclaredLen = buf.readUInt32BE(start - 4);
  if (qrcDeclaredLen !== slotLen) {
    throw new Error(
      `QRC length header mismatch for moonlight.svg: header=${qrcDeclaredLen}, measured=${slotLen}`,
    );
  }
  if (replacement.length > slotLen) {
    throw new Error(
      `SilkWarp SVG (${replacement.length} B) exceeds moonlight.svg QRC slot (${slotLen} B)`,
    );
  }

  const padded = Buffer.alloc(slotLen, 0x20); // trailing XML whitespace
  replacement.copy(padded, 0);
  padded.copy(buf, start);
  fs.writeFileSync(exePath, buf);
  return { status: "patched", slotBytes: slotLen, svgBytes: replacement.length };
}

/**
 * electron-builder `afterPack` hook.
 *
 * Embeds `build/icon.ico` and SilkWarp metadata natively into BOTH:
 *   1. `SilkWarp.exe` (Electron shell, since `signAndEditExecutable: false` skips online winCodeSign download)
 *   2. `resources/moonlight/Moonlight.exe` (remote stream window — strips Qt's `IDI_ICON1`,
 *      embeds SilkWarp's multi-DPI `icon.ico` at `#1`, and patches Qt QRC `:/res/moonlight.svg`
 *      so Windows Taskbar, Alt+Tab, and the stream window's top-left title bar icon all render
 *      SilkWarp's crisp blue brand icon natively in-process).
 */
exports.default = async function afterPack(context) {
  if (context.electronPlatformName !== "win32") return;

  const projectRoot = path.resolve(__dirname, "..");
  const iconPath = path.join(projectRoot, "build", "icon.ico");
  if (!fs.existsSync(iconPath)) {
    console.warn(`[afterPack] Missing icon file: ${iconPath}`);
    return;
  }

  const rceditCandidates = [
    path.join(projectRoot, "node_modules", "electron-winstaller", "vendor", "rcedit.exe"),
    path.join(projectRoot, "node_modules", "rcedit", "bin", "rcedit-x64.exe"),
    path.join(projectRoot, "node_modules", "rcedit", "bin", "rcedit.exe"),
  ];
  const rcedit = rceditCandidates.find((p) => fs.existsSync(p));
  if (!rcedit) {
    console.warn("[afterPack] rcedit.exe not found; skipping native EXE icon embedding.");
    return;
  }

  const pkg = JSON.parse(fs.readFileSync(path.join(projectRoot, "package.json"), "utf8"));
  const version = String(pkg.version || "1.0.0");

  const targets = [
    {
      exe: path.join(context.appOutDir, "SilkWarp.exe"),
      productName: "SilkWarp",
      fileDescription: "SilkWarp 零配置极速远控",
      setVersion: true,
      stripOldIcons: false,
      patchMoonlightSvg: false,
    },
    {
      exe: path.join(context.appOutDir, "resources", "moonlight", "Moonlight.exe"),
      productName: "SilkWarp",
      fileDescription: "SilkWarp 远程画面引擎",
      setVersion: false,
      stripOldIcons: true,
      patchMoonlightSvg: true,
    },
  ];

  for (const target of targets) {
    if (!fs.existsSync(target.exe)) {
      console.warn(`[afterPack] Skipping missing executable: ${target.exe}`);
      continue;
    }
    if (target.stripOldIcons) {
      const stripped = stripExistingIconsWin32(target.exe);
      console.log(`[afterPack] Stripped ${stripped} legacy icon resource(s) from ${path.relative(context.appOutDir, target.exe)}`);
    }
    const args = [
      target.exe,
      "--set-icon",
      iconPath,
      "--set-version-string",
      "ProductName",
      target.productName,
      "--set-version-string",
      "FileDescription",
      target.fileDescription,
    ];
    if (target.setVersion) {
      args.push("--set-file-version", version, "--set-product-version", version);
    }
    execFileSync(rcedit, args, { stdio: "inherit", windowsHide: true });
    console.log(`[afterPack] Embedded SilkWarp icon into ${path.relative(context.appOutDir, target.exe)}`);
    if (target.patchMoonlightSvg) {
      const svgRes = patchMoonlightEmbeddedSvg(target.exe);
      console.log(
        `[afterPack] Patched embedded moonlight.svg in ${path.relative(context.appOutDir, target.exe)}: ${svgRes.status} (${svgRes.slotBytes} B slot)`,
      );
    }
  }
};

exports.patchMoonlightEmbeddedSvg = patchMoonlightEmbeddedSvg;
exports.SILKWARP_EMBEDDED_SVG = SILKWARP_EMBEDDED_SVG;
