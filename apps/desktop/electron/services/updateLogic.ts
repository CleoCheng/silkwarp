/**
 * Pure semver, GitHub release payload parsing, URL safety validation, and
 * SHA-256 verification helpers for SilkWarp desktop auto-updates.
 *
 * Zero `electron` imports so Node's built-in test runner can exercise every edge case.
 */

import crypto from "node:crypto";
import fs from "node:fs";

export interface UpdateReleaseInfo {
  version: string;
  tagName: string;
  name: string;
  publishedAt: string;
  notes: string;
  releaseUrl: string;
  downloadUrl: string;
  assetName: string;
  sizeBytes: number;
  sha256: string | null;
  /** Ordered download candidates (domestic mirror first, GitHub last). */
  mirrorUrls?: string[];
  /** Where the update metadata came from. */
  source?: "mirror" | "github";
}

export interface UpdateCheckResult {
  status: "up_to_date" | "available" | "error";
  currentVersion: string;
  latestVersion?: string;
  hasUpdate: boolean;
  release?: UpdateReleaseInfo;
  message: string;
}

export interface UpdateDownloadProgress {
  phase: "downloading" | "verifying" | "ready" | "error";
  version: string;
  downloadedBytes: number;
  totalBytes: number;
  percent: number;
  filePath?: string;
  message?: string;
}

export interface UpdateDownloadResult {
  ok: boolean;
  filePath?: string;
  version: string;
  sha256Verified: boolean;
  actualSha256?: string;
  message: string;
}

const ALLOWED_UPDATE_HOSTS = new Set([
  "github.com",
  "objects.githubusercontent.com",
  "release-assets.githubusercontent.com",
  "github-releases.githubusercontent.com",
]);

const SHA256_DIGEST_FIELD = /^sha256:([a-fA-F0-9]{64})$/i;
const HEX_64 = /\b([a-fA-F0-9]{64})\b/;

export function parseSemver(version: string): [number, number, number] | null {
  if (typeof version !== "string") return null;
  const match = /^v?(\d+)\.(\d+)\.(\d+)(?:[-+][0-9A-Za-z.-]+)?$/.exec(version.trim());
  if (!match) return null;
  return [Number(match[1]), Number(match[2]), Number(match[3])];
}

export function compareSemver(a: string, b: string): number {
  const pa = parseSemver(a);
  const pb = parseSemver(b);
  if (!pa || !pb) return 0;
  for (let i = 0; i < 3; i++) {
    if (pa[i] > pb[i]) return 1;
    if (pa[i] < pb[i]) return -1;
  }
  return 0;
}

export function isAllowedUpdateDownloadUrl(rawUrl: string, trustedHosts: readonly string[] = []): boolean {
  if (typeof rawUrl !== "string" || !rawUrl.trim()) return false;
  try {
    const parsed = new URL(rawUrl.trim());
    if (parsed.protocol !== "https:") return false;
    const host = parsed.hostname.toLowerCase();
    if (ALLOWED_UPDATE_HOSTS.has(host)) return true;
    return trustedHosts.some((h) => typeof h === "string" && h.trim().toLowerCase() === host);
  } catch {
    return false;
  }
}

/**
 * Returns the HTTPS control-plane base URL (no trailing slash) used as the
 * domestic update mirror, or `null` when `apiUrl` is missing or not HTTPS.
 */
export function resolveUpdateMirrorBase(apiUrl: string | null | undefined): string | null {
  if (typeof apiUrl !== "string" || !apiUrl.trim()) return null;
  try {
    const parsed = new URL(apiUrl.trim());
    if (parsed.protocol !== "https:") return null;
    parsed.search = "";
    parsed.hash = "";
    return parsed.toString().replace(/\/+$/, "");
  } catch {
    return null;
  }
}

export function githubInstallerUrl(version: string, assetName: string): string {
  return `https://github.com/CleoCheng/silkwarp/releases/download/v${encodeURIComponent(version)}/${encodeURIComponent(assetName)}`;
}

/** Hosts trusted for a given release: GitHub + every HTTPS host in `mirrorUrls`. */
export function collectTrustedUpdateHosts(release: Pick<UpdateReleaseInfo, "mirrorUrls" | "downloadUrl">): string[] {
  const hosts = new Set<string>();
  for (const raw of [release.downloadUrl, ...(release.mirrorUrls ?? [])]) {
    try {
      const u = new URL(raw);
      if (u.protocol === "https:") hosts.add(u.hostname.toLowerCase());
    } catch {
      // ignore malformed entries
    }
  }
  return Array.from(hosts);
}

/**
 * Parses the self-hosted `/api/updates/latest` manifest served by the SilkWarp
 * control plane. The manifest is fetched over HTTPS from the user's own control
 * plane and always carries a mandatory SHA-256, so every download candidate
 * (mirror, extra mirrors, GitHub fallback) is integrity-verified after download.
 */
export function parseSelfHostedManifest(
  currentVersion: string,
  payload: unknown,
  mirrorBase: string,
): UpdateCheckResult {
  const invalid = (message: string): UpdateCheckResult => ({
    status: "error",
    currentVersion,
    hasUpdate: false,
    message,
  });
  const base = resolveUpdateMirrorBase(mirrorBase);
  if (!base) return invalid("国内更新镜像地址无效");
  if (!payload || typeof payload !== "object" || Array.isArray(payload)) {
    return invalid("国内更新镜像返回了无效格式");
  }
  const obj = payload as Record<string, unknown>;
  const parsedLatest = parseSemver(typeof obj.version === "string" ? obj.version : "");
  if (!parsedLatest) return invalid("国内更新镜像版本号无效");
  const latestVersion = parsedLatest.join(".");

  if (compareSemver(latestVersion, currentVersion) <= 0) {
    return {
      status: "up_to_date",
      currentVersion,
      latestVersion,
      hasUpdate: false,
      message: `当前已是最新版本 v${currentVersion}`,
    };
  }

  const assetName = typeof obj.file === "string" ? obj.file.trim() : "";
  const sha256 = typeof obj.sha256 === "string" && /^[a-fA-F0-9]{64}$/.test(obj.sha256.trim())
    ? obj.sha256.trim().toUpperCase()
    : null;
  const sizeBytes = typeof obj.size === "number" && Number.isFinite(obj.size) && obj.size > 0 ? obj.size : 0;
  const downloadPath = typeof obj.download_path === "string" ? obj.download_path.trim() : "";
  if (!/^SilkWarp-Setup-[\w.-]+\.exe$/i.test(assetName) || !sha256 || !downloadPath) {
    return invalid(`发现新版本 v${latestVersion}，但国内镜像缺少有效的安装包或校验值`);
  }

  let primaryUrl = "";
  try {
    const resolved = new URL(downloadPath, `${base}/`);
    if (resolved.protocol === "https:" && resolved.hostname === new URL(base).hostname) {
      primaryUrl = resolved.toString();
    }
  } catch {
    primaryUrl = "";
  }
  if (!primaryUrl) {
    return invalid(`发现新版本 v${latestVersion}，但国内镜像下载地址未通过安全校验`);
  }

  const extraMirrors = Array.isArray(obj.mirrors)
    ? (obj.mirrors as unknown[]).filter(
        (m): m is string => typeof m === "string" && /^https:\/\//i.test(m.trim()),
      ).map((m) => m.trim())
    : [];
  const githubUrl = githubInstallerUrl(latestVersion, assetName);
  // Manifest-declared high-bandwidth mirrors first, the control plane itself as a
  // reliable domestic fallback, GitHub last.
  const mirrorUrls = Array.from(new Set([...extraMirrors, primaryUrl, githubUrl]));
  const tagName = `v${latestVersion}`;
  const releaseUrl =
    typeof obj.github_url === "string" && /^https:\/\/github\.com\//i.test(obj.github_url)
      ? obj.github_url
      : `https://github.com/CleoCheng/silkwarp/releases/tag/${tagName}`;
  const notes = typeof obj.notes === "string" ? summarizeNotes(obj.notes) : "";

  return {
    status: "available",
    currentVersion,
    latestVersion,
    hasUpdate: true,
    release: {
      version: latestVersion,
      tagName,
      name: typeof obj.name === "string" && obj.name.trim() ? obj.name.trim() : `SilkWarp ${tagName}`,
      publishedAt: typeof obj.published_at === "string" ? obj.published_at : "",
      notes,
      releaseUrl,
      downloadUrl: mirrorUrls[0],
      assetName,
      sizeBytes,
      sha256,
      mirrorUrls,
      source: "mirror",
    },
    message: `发现新版本 v${latestVersion}（国内高速镜像）`,
  };
}

export function extractSha256FromRelease(
  asset: { name?: string; digest?: string } | null,
  body: string,
): string | null {
  if (asset && typeof asset.digest === "string") {
    const m = SHA256_DIGEST_FIELD.exec(asset.digest.trim());
    if (m) return m[1].toUpperCase();
  }

  if (typeof body !== "string" || !body.trim()) return null;
  const lines = body.split(/\r?\n/);
  const assetNameLower = asset?.name ? asset.name.toLowerCase() : "";

  if (assetNameLower) {
    for (const line of lines) {
      if (line.toLowerCase().includes(assetNameLower)) {
        const m = HEX_64.exec(line);
        if (m) return m[1].toUpperCase();
      }
    }
  }

  for (const line of lines) {
    if (/sha-?256|校验/i.test(line)) {
      const m = HEX_64.exec(line);
      if (m) return m[1].toUpperCase();
    }
  }
  return null;
}

function summarizeNotes(rawBody: string): string {
  const lines = rawBody
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0 && !/^[a-fA-F0-9]{64}$/.test(line));
  const compact = lines.slice(0, 14).join("\n");
  return compact.length > 800 ? `${compact.slice(0, 797)}...` : compact;
}

export function parseLatestReleasePayload(currentVersion: string, payload: unknown): UpdateCheckResult {
  if (!payload || typeof payload !== "object" || Array.isArray(payload)) {
    return {
      status: "error",
      currentVersion,
      hasUpdate: false,
      message: "更新服务器返回了无效格式",
    };
  }

  const obj = payload as Record<string, unknown>;
  if (obj.draft === true) {
    return {
      status: "up_to_date",
      currentVersion,
      hasUpdate: false,
      message: "当前已是最新正式版本",
    };
  }

  const tagName = typeof obj.tag_name === "string" ? obj.tag_name.trim() : "";
  const parsedLatest = parseSemver(tagName);
  if (!parsedLatest) {
    return {
      status: "error",
      currentVersion,
      hasUpdate: false,
      message: `无法解析最新版本号: ${tagName || "未知"}`,
    };
  }

  const latestVersion = parsedLatest.join(".");
  const hasUpdate = compareSemver(latestVersion, currentVersion) > 0;
  const releaseUrl =
    typeof obj.html_url === "string" && obj.html_url
      ? obj.html_url
      : `https://github.com/CleoCheng/silkwarp/releases/tag/${encodeURIComponent(tagName)}`;
  const body = typeof obj.body === "string" ? obj.body : "";
  const releaseName = typeof obj.name === "string" && obj.name.trim() ? obj.name.trim() : `SilkWarp v${latestVersion}`;
  const publishedAt = typeof obj.published_at === "string" ? obj.published_at : "";

  const assets = Array.isArray(obj.assets) ? (obj.assets as Record<string, unknown>[]) : [];
  const exeAsset = assets.find((a) => {
    const name = typeof a?.name === "string" ? a.name.trim() : "";
    return /^SilkWarp-Setup-.*\.exe$/i.test(name) && !name.toLowerCase().endsWith(".blockmap");
  });

  if (!hasUpdate) {
    return {
      status: "up_to_date",
      currentVersion,
      latestVersion,
      hasUpdate: false,
      message: `当前已是最新版本 v${currentVersion}`,
    };
  }

  const assetName = exeAsset && typeof exeAsset.name === "string" ? exeAsset.name.trim() : "";
  const downloadUrl =
    exeAsset && typeof exeAsset.browser_download_url === "string"
      ? exeAsset.browser_download_url.trim()
      : "";

  if (!exeAsset || !assetName || !isAllowedUpdateDownloadUrl(downloadUrl)) {
    return {
      status: "error",
      currentVersion,
      latestVersion,
      hasUpdate: false,
      message: `发现新版本 v${latestVersion}，但未找到有效的 Windows 安装包资源`,
    };
  }

  const sha256 = extractSha256FromRelease(
    {
      name: assetName,
      digest: typeof exeAsset.digest === "string" ? exeAsset.digest : undefined,
    },
    body,
  );

  const sizeBytes =
    typeof exeAsset.size === "number" && Number.isFinite(exeAsset.size) && exeAsset.size >= 0
      ? exeAsset.size
      : 0;

  return {
    status: "available",
    currentVersion,
    latestVersion,
    hasUpdate: true,
    release: {
      version: latestVersion,
      tagName,
      name: releaseName,
      publishedAt,
      notes: summarizeNotes(body),
      releaseUrl,
      downloadUrl,
      assetName,
      sizeBytes,
      sha256,
      mirrorUrls: [downloadUrl],
      source: "github",
    },
    message: `发现新版本 v${latestVersion}`,
  };
}

export async function verifyFileSha256(filePath: string, expectedSha256: string): Promise<boolean> {
  const expected = expectedSha256.trim().toLowerCase();
  if (!/^[a-f0-9]{64}$/.test(expected)) return false;

  const actual = await new Promise<string>((resolve, reject) => {
    const hash = crypto.createHash("sha256");
    const stream = fs.createReadStream(filePath);
    stream.on("data", (chunk: Buffer | string) => hash.update(chunk));
    stream.on("end", () => resolve(hash.digest("hex").toLowerCase()));
    stream.on("error", reject);
  });

  return actual === expected;
}
