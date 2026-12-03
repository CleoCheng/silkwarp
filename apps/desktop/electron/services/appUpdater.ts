/**
 * Electron-backed update check, verified installer download, and handoff.
 *
 * Update source priority:
 *   1. The user's own control plane (`<apiUrl>/api/updates/latest`) — a domestic
 *      HTTPS mirror that is fast without a proxy/VPN.
 *   2. GitHub Releases API (fallback when the mirror is unreachable or has no release).
 *
 * Downloads try every candidate URL in order (mirror → extra mirrors → GitHub),
 * resume interrupted transfers with HTTP Range, abort stalled connections, and
 * always verify SHA-256 before the installer can be launched.
 */

import { app, net, shell } from "electron";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import {
  collectTrustedUpdateHosts,
  isAllowedUpdateDownloadUrl,
  parseLatestReleasePayload,
  parseSelfHostedManifest,
  resolveUpdateMirrorBase,
  type UpdateCheckResult,
  type UpdateDownloadProgress,
  type UpdateDownloadResult,
  type UpdateReleaseInfo,
} from "./updateLogic";

export {
  compareSemver,
  extractSha256FromRelease,
  isAllowedUpdateDownloadUrl,
  parseLatestReleasePayload,
  parseSelfHostedManifest,
  parseSemver,
  verifyFileSha256,
  type UpdateCheckResult,
  type UpdateDownloadProgress,
  type UpdateDownloadResult,
  type UpdateReleaseInfo,
} from "./updateLogic";

export const GITHUB_LATEST_RELEASE_API =
  "https://api.github.com/repos/CleoCheng/silkwarp/releases/latest";

const MIRROR_CHECK_TIMEOUT_MS = 6_000;
const GITHUB_CHECK_TIMEOUT_MS = 10_000;
/** Abort a connection that delivers no bytes for this long, then resume / switch source. */
const DOWNLOAD_STALL_TIMEOUT_MS = 25_000;
const CONNECT_TIMEOUT_MS = 12_000;
const MAX_ATTEMPTS_PER_SOURCE = 3;

let downloadInFlight: Promise<UpdateDownloadResult> | null = null;
/**
 * Release metadata obtained by the main process itself. Renderer-supplied
 * release objects are never trusted for download URLs / hashes.
 */
let lastCheckedRelease: UpdateReleaseInfo | null = null;

function rememberCheckResult(result: UpdateCheckResult): UpdateCheckResult {
  if (result.hasUpdate && result.release) {
    lastCheckedRelease = result.release;
  }
  return result;
}

/** Picks the main-process-verified release matching the renderer's requested version. */
export function resolveTrustedRelease(
  requested: Pick<UpdateReleaseInfo, "version"> | null | undefined,
  trusted: UpdateReleaseInfo | null = lastCheckedRelease,
): UpdateReleaseInfo | null {
  if (!requested || !trusted) return null;
  return requested.version === trusted.version ? trusted : null;
}

function sanitizeAssetFilename(assetName: string, version: string): string {
  const base = path.basename(assetName || "").replace(/[^\w.-]/g, "");
  if (/^SilkWarp-Setup-.*\.exe$/i.test(base)) {
    return base;
  }
  const cleanVer = version.replace(/[^\w.-]/g, "") || "latest";
  return `SilkWarp-Setup-${cleanVer}.exe`;
}

async function checkSelfHostedMirror(currentVersion: string, mirrorBase: string): Promise<UpdateCheckResult | null> {
  try {
    const resp = await net.fetch(`${mirrorBase}/api/updates/latest`, {
      headers: { Accept: "application/json", "User-Agent": `SilkWarp-Desktop/${currentVersion}` },
      cache: "no-store",
      signal: AbortSignal.timeout(MIRROR_CHECK_TIMEOUT_MS),
    });
    if (!resp.ok) return null;
    const result = parseSelfHostedManifest(currentVersion, await resp.json(), mirrorBase);
    return result.status === "error" ? null : result;
  } catch {
    return null;
  }
}

async function checkGithub(currentVersion: string): Promise<UpdateCheckResult> {
  try {
    const resp = await net.fetch(GITHUB_LATEST_RELEASE_API, {
      headers: {
        Accept: "application/vnd.github+json",
        "User-Agent": `SilkWarp-Desktop/${currentVersion}`,
      },
      signal: AbortSignal.timeout(GITHUB_CHECK_TIMEOUT_MS),
    });

    if (!resp.ok) {
      return {
        status: "error",
        currentVersion,
        hasUpdate: false,
        message: `检查更新失败 (HTTP ${resp.status})`,
      };
    }

    const payload: unknown = await resp.json();
    return parseLatestReleasePayload(currentVersion, payload);
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    return {
      status: "error",
      currentVersion,
      hasUpdate: false,
      message: `检查更新失败：${msg}`,
    };
  }
}

/**
 * Checks the domestic control-plane mirror first; falls back to GitHub only when
 * the mirror is unreachable, returns no release, or returns an invalid manifest.
 */
export async function checkForUpdates(
  currentVersion = app.getVersion(),
  apiUrl?: string | null,
): Promise<UpdateCheckResult> {
  const mirrorBase = resolveUpdateMirrorBase(apiUrl);
  if (mirrorBase) {
    const mirrored = await checkSelfHostedMirror(currentVersion, mirrorBase);
    if (mirrored) return rememberCheckResult(mirrored);
  }
  return rememberCheckResult(await checkGithub(currentVersion));
}

export async function downloadUpdate(
  release: UpdateReleaseInfo,
  onProgress?: (progress: UpdateDownloadProgress) => void,
): Promise<UpdateDownloadResult> {
  if (downloadInFlight) {
    return downloadInFlight;
  }

  const trusted = resolveTrustedRelease(release);
  if (!trusted) {
    return {
      ok: false,
      version: release?.version || "",
      sha256Verified: false,
      message: "请先点击「检查更新」获取最新版本信息后再下载",
    };
  }

  downloadInFlight = runDownloadUpdate(trusted, onProgress).finally(() => {
    downloadInFlight = null;
  });
  return downloadInFlight;
}

export function isUpdateDownloadInFlight(): boolean {
  return downloadInFlight !== null;
}

async function computeFileSha256Hex(filePath: string): Promise<string> {
  return new Promise((resolve, reject) => {
    const hash = crypto.createHash("sha256");
    const stream = fs.createReadStream(filePath);
    stream.on("data", (chunk: Buffer | string) => hash.update(chunk));
    stream.on("end", () => resolve(hash.digest("hex").toUpperCase()));
    stream.on("error", reject);
  });
}

function sourceLabel(url: string): string {
  try {
    const host = new URL(url).hostname.toLowerCase();
    if (host.endsWith("github.com") || host.endsWith("githubusercontent.com")) return "GitHub";
    return new URL(url).pathname.includes("/silkwarp/downloads/") ? "控制中心镜像" : "国内高速镜像";
  } catch {
    return "下载源";
  }
}

type AttemptOutcome =
  | { kind: "complete"; totalBytes: number }
  | { kind: "retry"; message: string }
  | { kind: "fatal"; message: string };

/**
 * Streams one source into `partPath`, appending from the existing `.part` size
 * via HTTP Range when possible. Returns `retry` on stalls / network errors so
 * the caller can resume on the same source or move on to the next one.
 */
async function downloadFromSource(
  url: string,
  partPath: string,
  release: UpdateReleaseInfo,
  trustedHosts: string[],
  onProgress?: (progress: UpdateDownloadProgress) => void,
): Promise<AttemptOutcome> {
  let existing = 0;
  try {
    existing = fs.statSync(partPath).size;
  } catch {
    existing = 0;
  }
  if (release.sizeBytes > 0 && existing > release.sizeBytes) {
    await fs.promises.unlink(partPath).catch(() => {});
    existing = 0;
  }
  if (release.sizeBytes > 0 && existing === release.sizeBytes) {
    return { kind: "complete", totalBytes: existing };
  }

  const controller = new AbortController();
  let stallTimer: NodeJS.Timeout | null = setTimeout(() => controller.abort(), CONNECT_TIMEOUT_MS);
  const armStall = () => {
    if (stallTimer) clearTimeout(stallTimer);
    stallTimer = setTimeout(() => controller.abort(), DOWNLOAD_STALL_TIMEOUT_MS);
  };
  let writeStream: fs.WriteStream | null = null;

  try {
    const headers: Record<string, string> = { "User-Agent": `SilkWarp-Desktop/${app.getVersion()}` };
    if (existing > 0) headers.Range = `bytes=${existing}-`;
    const resp = await net.fetch(url, { headers, signal: controller.signal });
    armStall();

    if (resp.url && !isAllowedUpdateDownloadUrl(resp.url, trustedHosts)) {
      return { kind: "fatal", message: "更新重定向域名未通过安全校验" };
    }
    if (resp.status === 416 && existing > 0) {
      // Server says our partial file is already complete (or invalid): verify by hash.
      return { kind: "complete", totalBytes: existing };
    }
    if (!resp.ok || !resp.body) {
      return { kind: "retry", message: `下载更新失败 (HTTP ${resp.status})` };
    }

    const resumed = resp.status === 206 && existing > 0;
    if (!resumed) existing = 0;
    const contentLength = Number(resp.headers.get("content-length")) || 0;
    const totalBytes = release.sizeBytes || (contentLength > 0 ? existing + contentLength : 0);

    writeStream = fs.createWriteStream(partPath, { flags: resumed ? "a" : "w" });
    const stream = writeStream;
    const reader = resp.body.getReader();
    let downloadedBytes = existing;
    let lastEmitAt = 0;
    const label = sourceLabel(url);

    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      if (!value || value.byteLength === 0) continue;
      armStall();
      const chunk = Buffer.from(value);
      downloadedBytes += chunk.length;
      if (!stream.write(chunk)) {
        await new Promise<void>((resolve, reject) => {
          stream.once("drain", resolve);
          stream.once("error", reject);
        });
      }
      const now = Date.now();
      if (now - lastEmitAt >= 150) {
        lastEmitAt = now;
        onProgress?.({
          phase: "downloading",
          version: release.version,
          downloadedBytes,
          totalBytes,
          percent: totalBytes > 0 ? Math.min(99, Math.round((downloadedBytes / totalBytes) * 100)) : 0,
          message: `正在从${label}下载…`,
        });
      }
    }

    await new Promise<void>((resolve, reject) => {
      stream.once("finish", resolve);
      stream.once("error", reject);
      stream.end();
    });
    writeStream = null;

    if (release.sizeBytes > 0 && downloadedBytes < release.sizeBytes) {
      return { kind: "retry", message: "下载连接提前中断，正在断点续传…" };
    }
    return { kind: "complete", totalBytes: downloadedBytes };
  } catch (err) {
    const aborted = controller.signal.aborted;
    return {
      kind: "retry",
      message: aborted ? "下载连接停滞，正在断点续传…" : `下载中断：${err instanceof Error ? err.message : String(err)}`,
    };
  } finally {
    if (stallTimer) clearTimeout(stallTimer);
    if (writeStream) {
      const ws = writeStream;
      await new Promise<void>((resolve) => {
        ws.once("close", resolve);
        ws.end();
      }).catch(() => {});
    }
  }
}

async function runDownloadUpdate(
  release: UpdateReleaseInfo,
  onProgress?: (progress: UpdateDownloadProgress) => void,
): Promise<UpdateDownloadResult> {
  const trustedHosts = release ? collectTrustedUpdateHosts(release) : [];
  const candidates = release
    ? Array.from(new Set([...(release.mirrorUrls ?? []), release.downloadUrl])).filter((u) =>
        isAllowedUpdateDownloadUrl(u, trustedHosts),
      )
    : [];
  // A mirror-sourced release must carry a SHA-256 since its host is user-operated.
  const needsHash = Boolean(release?.source === "mirror" || candidates.some((u) => sourceLabel(u) !== "GitHub"));
  if (!release || candidates.length === 0 || (needsHash && !release.sha256)) {
    return {
      ok: false,
      version: release?.version || "",
      sha256Verified: false,
      message: "更新下载地址未通过安全校验",
    };
  }

  const updatesDir = path.join(app.getPath("userData"), "updates");
  await fs.promises.mkdir(updatesDir, { recursive: true });
  const safeName = sanitizeAssetFilename(release.assetName, release.version);
  const finalPath = path.join(updatesDir, safeName);
  const partPath = `${finalPath}.part`;
  const expectedSha = release.sha256 ? release.sha256.trim().toUpperCase() : "";

  if (expectedSha && fs.existsSync(finalPath)) {
    try {
      const existingHex = await computeFileSha256Hex(finalPath);
      if (existingHex === expectedSha) {
        const size = fs.statSync(finalPath).size;
        onProgress?.({
          phase: "ready",
          version: release.version,
          downloadedBytes: size,
          totalBytes: size,
          percent: 100,
          filePath: finalPath,
          message: "安装包已下载并校验通过",
        });
        return {
          ok: true,
          filePath: finalPath,
          version: release.version,
          sha256Verified: true,
          actualSha256: existingHex,
          message: "安装包已就绪（SHA-256 校验通过）",
        };
      }
    } catch {
      // fall through and re-download cleanly
    }
  }

  let lastMessage = "下载失败";
  for (const url of candidates) {
    for (let attempt = 0; attempt < MAX_ATTEMPTS_PER_SOURCE; attempt++) {
      const sizeBefore = fs.existsSync(partPath) ? fs.statSync(partPath).size : 0;
      const outcome = await downloadFromSource(url, partPath, release, trustedHosts, onProgress);
      if (outcome.kind === "fatal") {
        lastMessage = outcome.message;
        break;
      }
      if (outcome.kind === "retry") {
        lastMessage = outcome.message;
        const sizeAfter = fs.existsSync(partPath) ? fs.statSync(partPath).size : 0;
        // Unreachable source (no bytes at all): fail over to the next source right
        // away instead of burning retries; mid-transfer drops resume on the same source.
        if (sizeAfter <= sizeBefore && attempt >= 1) break;
        await new Promise((r) => setTimeout(r, 800 * (attempt + 1)));
        continue;
      }

      const totalBytes = outcome.totalBytes;
      onProgress?.({
        phase: "verifying",
        version: release.version,
        downloadedBytes: totalBytes,
        totalBytes,
        percent: 100,
        message: "正在校验安装包 SHA-256 完整性…",
      });
      const actualSha256 = await computeFileSha256Hex(partPath).catch(() => "");
      if (expectedSha && actualSha256 !== expectedSha) {
        // Corrupted / mismatched source: discard and try the next source from scratch.
        await fs.promises.unlink(partPath).catch(() => {});
        lastMessage = "安装包 SHA-256 校验失败，已自动清理并切换下载源";
        break;
      }

      await fs.promises.unlink(finalPath).catch(() => {});
      await fs.promises.rename(partPath, finalPath);
      const sha256Verified = Boolean(expectedSha);
      onProgress?.({
        phase: "ready",
        version: release.version,
        downloadedBytes: totalBytes,
        totalBytes,
        percent: 100,
        filePath: finalPath,
        message: sha256Verified ? "下载完成，SHA-256 校验通过" : "下载完成，可点击立即安装",
      });
      return {
        ok: true,
        filePath: finalPath,
        version: release.version,
        sha256Verified,
        actualSha256,
        message: sha256Verified ? "下载完成且 SHA-256 校验通过" : "下载完成",
      };
    }
  }

  const msg = `下载失败：${lastMessage}（已保留进度，稍后重试将自动断点续传）`;
  onProgress?.({
    phase: "error",
    version: release.version,
    downloadedBytes: 0,
    totalBytes: release.sizeBytes,
    percent: 0,
    message: msg,
  });
  return { ok: false, version: release.version, sha256Verified: false, message: msg };
}

export async function launchDownloadedInstaller(
  filePath: string,
): Promise<{ ok: boolean; message: string }> {
  const updatesDir = path.resolve(app.getPath("userData"), "updates");
  const resolved = path.resolve(String(filePath || ""));
  const prefix = updatesDir.endsWith(path.sep) ? updatesDir : `${updatesDir}${path.sep}`;

  if (
    !resolved.toLowerCase().startsWith(prefix.toLowerCase()) ||
    !resolved.toLowerCase().endsWith(".exe")
  ) {
    return { ok: false, message: "安装程序路径无效或不在更新缓存目录内" };
  }

  try {
    const stat = fs.statSync(resolved);
    if (!stat.isFile()) {
      return { ok: false, message: "找不到已下载的安装程序" };
    }
  } catch {
    return { ok: false, message: "找不到已下载的安装程序，请重新下载" };
  }

  const openError = await shell.openPath(resolved);
  if (openError) {
    return { ok: false, message: `启动安装程序失败：${openError}` };
  }
  return { ok: true, message: "正在启动安装程序，SilkWarp 即将退出完成升级" };
}
