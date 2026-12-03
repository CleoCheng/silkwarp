"use strict";

const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

/**
 * electron-builder `afterPack` hook.
 *
 * Embeds `build/icon.ico` and SilkWarp metadata natively into BOTH:
 *   1. `SilkWarp.exe` (Electron shell, since `signAndEditExecutable: false` skips online winCodeSign download)
 *   2. `resources/moonlight/Moonlight.exe` (remote stream window — guarantees the Windows Taskbar,
 *      Alt+Tab switcher, and stream title bar always show SilkWarp's crisp multi-res brand icon
 *      instead of a blank white cross-process HICON or Moonlight's default icon).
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
    },
    {
      exe: path.join(context.appOutDir, "resources", "moonlight", "Moonlight.exe"),
      productName: "SilkWarp",
      fileDescription: "SilkWarp 远程画面引擎",
      setVersion: false,
    },
  ];

  for (const target of targets) {
    if (!fs.existsSync(target.exe)) {
      console.warn(`[afterPack] Skipping missing executable: ${target.exe}`);
      continue;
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
  }
};
