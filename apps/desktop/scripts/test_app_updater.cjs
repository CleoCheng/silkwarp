"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const crypto = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const {
  collectTrustedUpdateHosts,
  compareSemver,
  extractSha256FromRelease,
  githubInstallerUrl,
  isAllowedUpdateDownloadUrl,
  parseLatestReleasePayload,
  parseSelfHostedManifest,
  parseSemver,
  resolveUpdateMirrorBase,
  verifyFileSha256,
} = require("../dist-electron/services/updateLogic.js");

const MIRROR_BASE = "https://updates.example.com/silkwarp";

test("resolveUpdateMirrorBase & isAllowedUpdateDownloadUrl: only HTTPS control planes become trusted mirrors", () => {
  assert.equal(resolveUpdateMirrorBase("https://updates.example.com/silkwarp/"), MIRROR_BASE);
  assert.equal(resolveUpdateMirrorBase("https://updates.example.com/silkwarp?x=1#y"), MIRROR_BASE);
  assert.equal(resolveUpdateMirrorBase("http://updates.example.com/silkwarp"), null);
  assert.equal(resolveUpdateMirrorBase(""), null);
  assert.equal(resolveUpdateMirrorBase(undefined), null);

  const mirrorExe = `${MIRROR_BASE}/downloads/SilkWarp-Setup-3.11.0.exe`;
  assert.equal(isAllowedUpdateDownloadUrl(mirrorExe), false, "mirror host is untrusted by default");
  assert.equal(isAllowedUpdateDownloadUrl(mirrorExe, ["updates.example.com"]), true);
  assert.equal(isAllowedUpdateDownloadUrl(mirrorExe.replace("https:", "http:"), ["updates.example.com"]), false);
  assert.equal(isAllowedUpdateDownloadUrl("https://evil.example.com/x.exe", ["updates.example.com"]), false);
});

test("parseSelfHostedManifest: mirror-first candidates with mandatory SHA-256 and GitHub fallback", () => {
  const sha = "ab".repeat(32);
  const manifest = {
    version: "3.11.0",
    tag_name: "v3.11.0",
    name: "SilkWarp v3.11.0",
    file: "SilkWarp-Setup-3.11.0.exe",
    size: 161_000_000,
    sha256: sha,
    notes: "国内高速镜像更新\n- 断点续传",
    download_path: "downloads/SilkWarp-Setup-3.11.0.exe",
    github_url: "https://github.com/CleoCheng/silkwarp/releases/tag/v3.11.0",
    mirrors: ["https://fast.example.net/SilkWarp-Setup-3.11.0.exe", "http://insecure.example.net/x.exe"],
  };

  const avail = parseSelfHostedManifest("3.10.1", manifest, MIRROR_BASE);
  assert.equal(avail.status, "available");
  assert.equal(avail.hasUpdate, true);
  assert.equal(avail.release.source, "mirror");
  assert.equal(avail.release.sha256, sha.toUpperCase());
  assert.equal(avail.release.downloadUrl, "https://fast.example.net/SilkWarp-Setup-3.11.0.exe");
  assert.deepEqual(avail.release.mirrorUrls, [
    "https://fast.example.net/SilkWarp-Setup-3.11.0.exe",
    `${MIRROR_BASE}/downloads/SilkWarp-Setup-3.11.0.exe`,
    githubInstallerUrl("3.11.0", "SilkWarp-Setup-3.11.0.exe"),
  ]);

  // Without extra mirrors the control plane itself is the first source.
  const noExtra = parseSelfHostedManifest("3.10.1", { ...manifest, mirrors: undefined }, MIRROR_BASE);
  assert.deepEqual(noExtra.release.mirrorUrls, [
    `${MIRROR_BASE}/downloads/SilkWarp-Setup-3.11.0.exe`,
    githubInstallerUrl("3.11.0", "SilkWarp-Setup-3.11.0.exe"),
  ]);
  assert.deepEqual(collectTrustedUpdateHosts(avail.release).sort(), [
    "fast.example.net",
    "github.com",
    "updates.example.com",
  ]);

  const upToDate = parseSelfHostedManifest("3.11.0", manifest, MIRROR_BASE);
  assert.equal(upToDate.status, "up_to_date");
  assert.equal(upToDate.hasUpdate, false);

  assert.equal(parseSelfHostedManifest("3.10.1", { ...manifest, sha256: "" }, MIRROR_BASE).status, "error");
  assert.equal(parseSelfHostedManifest("3.10.1", { ...manifest, file: "evil.exe" }, MIRROR_BASE).status, "error");
  assert.equal(
    parseSelfHostedManifest("3.10.1", { ...manifest, download_path: "https://evil.example.com/x.exe" }, MIRROR_BASE).status,
    "error",
    "download_path must stay on the control-plane host",
  );
  assert.equal(parseSelfHostedManifest("3.10.1", manifest, "http://updates.example.com/silkwarp").status, "error");
  assert.equal(parseSelfHostedManifest("3.10.1", null, MIRROR_BASE).status, "error");
});

test("parseSemver & compareSemver: compares major/minor/patch accurately", () => {
  assert.deepEqual(parseSemver("v3.3.0"), [3, 3, 0]);
  assert.deepEqual(parseSemver("3.2.1-rc.1"), [3, 2, 1]);
  assert.equal(parseSemver("not-a-version"), null);

  assert.equal(compareSemver("3.3.0", "3.2.0"), 1);
  assert.equal(compareSemver("3.10.0", "3.9.9"), 1);
  assert.equal(compareSemver("v3.3.0", "3.3.0"), 0);
  assert.equal(compareSemver("3.2.0", "3.3.0"), -1);
});

test("isAllowedUpdateDownloadUrl: restricts downloads to official GitHub HTTPS origins", () => {
  assert.equal(
    isAllowedUpdateDownloadUrl("https://github.com/CleoCheng/silkwarp/releases/download/v3.3.0/SilkWarp-Setup-3.3.0.exe"),
    true,
  );
  assert.equal(
    isAllowedUpdateDownloadUrl("https://objects.githubusercontent.com/github-production-release-asset/123/SilkWarp.exe"),
    true,
  );
  assert.equal(
    isAllowedUpdateDownloadUrl("https://release-assets.githubusercontent.com/foo.exe"),
    true,
  );
  assert.equal(
    isAllowedUpdateDownloadUrl("http://github.com/CleoCheng/silkwarp/releases/download/v3.3.0/SilkWarp-Setup-3.3.0.exe"),
    false,
  );
  assert.equal(isAllowedUpdateDownloadUrl("https://evil.example.com/SilkWarp-Setup-3.3.0.exe"), false);
  assert.equal(isAllowedUpdateDownloadUrl("not a url"), false);
});

test("extractSha256FromRelease: prefers GitHub asset.digest and falls back to release body", () => {
  const hashA = "a".repeat(64);
  const hashB = "B".repeat(64);

  assert.equal(
    extractSha256FromRelease({ name: "SilkWarp-Setup-3.3.0.exe", digest: `sha256:${hashA}` }, `SHA-256: ${hashB}`),
    hashA.toUpperCase(),
  );

  assert.equal(
    extractSha256FromRelease(
      { name: "SilkWarp-Setup-3.3.0.exe" },
      `## Checksums\n- \`SilkWarp-Setup-3.3.0.exe\`: \`${hashB}\`\n`,
    ),
    hashB,
  );

  assert.equal(extractSha256FromRelease({ name: "SilkWarp-Setup-3.3.0.exe" }, "No hash present"), null);
});

test("parseLatestReleasePayload: parses newer release and ignores blockmap assets", () => {
  const hashHex = "1234567890abcdef".repeat(4);
  const payload = {
    tag_name: "v3.3.0",
    name: "SilkWarp v3.3.0",
    published_at: "2026-11-27T10:00:00Z",
    html_url: "https://github.com/CleoCheng/silkwarp/releases/tag/v3.3.0",
    body: `## 更新内容\n- 预编译原生 helper\nSHA-256: \`${hashHex}\``,
    draft: false,
    assets: [
      {
        name: "SilkWarp-Setup-3.3.0.exe.blockmap",
        browser_download_url:
          "https://github.com/CleoCheng/silkwarp/releases/download/v3.3.0/SilkWarp-Setup-3.3.0.exe.blockmap",
        size: 170000,
      },
      {
        name: "SilkWarp-Setup-3.3.0.exe",
        browser_download_url:
          "https://github.com/CleoCheng/silkwarp/releases/download/v3.3.0/SilkWarp-Setup-3.3.0.exe",
        size: 160000000,
        digest: `sha256:${hashHex}`,
      },
    ],
  };

  const avail = parseLatestReleasePayload("3.2.0", payload);
  assert.equal(avail.status, "available");
  assert.equal(avail.hasUpdate, true);
  assert.equal(avail.release.assetName, "SilkWarp-Setup-3.3.0.exe");
  assert.equal(avail.release.sha256, hashHex.toUpperCase());
  assert.equal(avail.release.source, "github");
  assert.deepEqual(avail.release.mirrorUrls, [avail.release.downloadUrl]);

  const upToDate = parseLatestReleasePayload("3.3.0", payload);
  assert.equal(upToDate.status, "up_to_date");
  assert.equal(upToDate.hasUpdate, false);

  const untrusted = parseLatestReleasePayload("3.2.0", {
    ...payload,
    assets: [
      {
        name: "SilkWarp-Setup-3.3.0.exe",
        browser_download_url: "https://untrusted.example.com/SilkWarp.exe",
        size: 1234,
      },
    ],
  });
  assert.equal(untrusted.status, "error");
  assert.equal(untrusted.hasUpdate, false);
});

test("verifyFileSha256: validates matching and mismatching temp file digests", async () => {
  const tmpFile = path.join(os.tmpdir(), `silkwarp-updater-test-${Date.now()}.bin`);
  const content = Buffer.from("silkwarp-v3.3.0-sha256-payload", "utf8");
  const expected = crypto.createHash("sha256").update(content).digest("hex");
  fs.writeFileSync(tmpFile, content);
  try {
    assert.equal(await verifyFileSha256(tmpFile, expected.toUpperCase()), true);
    assert.equal(await verifyFileSha256(tmpFile, "0".repeat(64)), false);
  } finally {
    fs.unlinkSync(tmpFile);
  }
});
