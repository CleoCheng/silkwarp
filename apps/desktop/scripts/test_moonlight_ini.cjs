"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const {
  MOONLIGHT_FAST_CONNECT_DEFAULTS,
  optimizeMoonlightIni,
  syncMoonlightCertFiles,
} = require("../dist-electron/services/moonlightIni.js");

test("optimizeMoonlightIni: inserts fast-connect defaults into [General] without touching certs or [hosts]", () => {
  const sampleIni = [
    "[General]",
    'certificate="@ByteArray(-----BEGIN CERTIFICATE-----\\nMIIBdata\\n-----END CERTIFICATE-----\\n)"',
    'key="@ByteArray(-----BEGIN PRIVATE KEY-----\\nMIIBkey\\n-----END PRIVATE KEY-----\\n)"',
    "uniqueid=cfc8f8f168723efd",
    "latestsupportedversion-v1=99.99.99.99",
    "",
    "[hosts]",
    "1\\hostname=Think",
    "1\\manualaddress=10.144.0.11",
    "1\\manualport=47989",
    "size=1",
    "",
    "[gcmapping]",
    "size=0",
    "",
  ].join("\r\n");

  const first = optimizeMoonlightIni(sampleIni);
  assert.equal(first.changed, true);
  assert.ok(first.content.includes("\r\n"), "CRLF line endings should be preserved");

  for (const [k, v] of Object.entries(MOONLIGHT_FAST_CONNECT_DEFAULTS)) {
    assert.ok(first.content.includes(`${k}=${v}`), `missing ${k}=${v}`);
  }
  assert.ok(
    first.content.includes('certificate="@ByteArray(-----BEGIN CERTIFICATE-----\\nMIIBdata\\n-----END CERTIFICATE-----\\n)"'),
    "certificate must remain intact",
  );
  assert.ok(first.content.includes("[hosts]\r\n1\\hostname=Think"), "[hosts] must remain intact");
  assert.ok(first.content.includes("[gcmapping]\r\nsize=0"), "[gcmapping] must remain intact");
  assert.ok(first.content.indexOf("confwarnings=false") < first.content.indexOf("[hosts]"));
  assert.ok(first.content.includes("connwarnings=false"));
  assert.ok(first.content.includes("gameopts=false"));
  assert.ok(first.content.includes("autoadjustbitrate=false"));
  assert.ok(first.content.includes("gamepadmouse=false"));
  assert.ok(first.content.includes("mouseacceleration=false"));

  const second = optimizeMoonlightIni(first.content);
  assert.equal(second.changed, false);
  assert.equal(second.content, first.content);
});

test("optimizeMoonlightIni: flips existing slow flags to false case-insensitively", () => {
  const sampleIni = [
    "[General]",
    "uniqueid=ABCDEF",
    "confwarnings=true",
    "mdns=true",
    "detectnetblocking=true",
    "backgroundgamepad=true",
    "richpresence=true",
    "mouseacceleration=true",
    "",
    "[hosts]",
    "size=0",
    "",
  ].join("\n");

  const res = optimizeMoonlightIni(sampleIni);
  assert.equal(res.changed, true);
  assert.ok(!res.content.includes("\r\n"), "LF line endings should be preserved");
  assert.ok(res.content.includes("confwarnings=false"));
  assert.ok(res.content.includes("mdns=false"));
  assert.ok(res.content.includes("detectnetblocking=false"));
  assert.ok(res.content.includes("backgroundgamepad=false"));
  assert.ok(res.content.includes("richpresence=false"));
  assert.ok(res.content.includes("mouseacceleration=false"));

  const again = optimizeMoonlightIni(res.content);
  assert.equal(again.changed, false);
});

test("optimizeMoonlightIni: creates [General] cleanly when input is empty", () => {
  const res = optimizeMoonlightIni("");
  assert.equal(res.changed, true);
  assert.match(res.content, /^\[General\]/);
  for (const [k, v] of Object.entries(MOONLIGHT_FAST_CONNECT_DEFAULTS)) {
    assert.ok(res.content.includes(`${k}=${v}`));
  }
  const second = optimizeMoonlightIni(res.content);
  assert.equal(second.changed, false);
});

test("syncMoonlightCertFiles: backs up valid certs and restores them into fresh installs with connwarnings=false", () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "silkwarp-cert-sync-"));
  try {
    const activeIni = path.join(tmp, "install-a", "Moonlight.ini");
    const freshIni = path.join(tmp, "install-b", "Moonlight.ini");
    const backupIni = path.join(tmp, "appdata", "moonlight-certs-backup.ini");

    const sampleValidIni = [
      "[General]",
      'certificate="@ByteArray(-----BEGIN CERTIFICATE-----\\nMIIBtest\\n-----END CERTIFICATE-----\\n)"',
      'key="@ByteArray(-----BEGIN PRIVATE KEY-----\\nMIIBkey\\n-----END PRIVATE KEY-----\\n)"',
      "uniqueid=abc1234567890def",
      "connwarnings=true",
      "",
      "[hosts]",
      "1\\hostname=Think",
      "size=1",
      "",
    ].join("\r\n");

    fs.mkdirSync(path.dirname(activeIni), { recursive: true });
    fs.writeFileSync(activeIni, sampleValidIni, "utf-8");

    // Step 1: backup from activeIni
    assert.equal(syncMoonlightCertFiles(activeIni, backupIni, []), true);
    assert.ok(fs.existsSync(backupIni), "backup file must be created");
    assert.ok(fs.readFileSync(backupIni, "utf-8").includes("uniqueid=abc1234567890def"));

    // Step 2: restore into freshIni (simulating upgrade/install dir switch)
    assert.equal(syncMoonlightCertFiles(freshIni, backupIni, []), true);
    assert.ok(fs.existsSync(freshIni), "fresh ini must be restored");
    const restored = fs.readFileSync(freshIni, "utf-8");
    assert.ok(restored.includes("uniqueid=abc1234567890def"), "uniqueid must be restored");
    assert.ok(restored.includes("1\\hostname=Think"), "[hosts] must be restored");
    assert.ok(restored.includes("connwarnings=false"), "restored ini must apply connwarnings=false");

    // Step 3: restore from extraRestoreSources (e.g. legacy install dir) when backup is absent
    const legacyOnlyIni = path.join(tmp, "install-c", "Moonlight.ini");
    const freshBackup = path.join(tmp, "appdata2", "moonlight-certs-backup.ini");
    assert.equal(syncMoonlightCertFiles(legacyOnlyIni, freshBackup, [activeIni]), true);
    assert.ok(fs.existsSync(legacyOnlyIni), "legacy fallback must restore into active ini");
    assert.ok(fs.existsSync(freshBackup), "legacy restore must also seed AppData backup");
    assert.ok(fs.readFileSync(legacyOnlyIni, "utf-8").includes("connwarnings=false"));
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
