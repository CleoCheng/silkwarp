"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const os = require("node:os");
const { spawn, spawnSync } = require("node:child_process");

const { PRIORITY_NORMAL, raiseProcessPriority } = require("../dist-electron/services/processPriority.js");
const {
  AUTO_START_TASK_PRIORITY,
  BOOT_TUNNEL_TASK_PRIORITY,
  autoStartTaskNeedsUpgrade,
  bootTaskNeedsPriorityUpgrade,
  buildAutoStartTaskXml,
  buildEasyTierBootTaskXml,
  parseScheduledTaskSettings,
  parseTaskPriorityFromXml,
} = require("../dist-electron/services/hostMaintenance.js");
const {
  PRIORITY_BOOST_ALLOWED_NAMES,
  buildRaisePriorityScript,
  parsePriorityMarker,
  raiseProcessPriorityByName,
} = require("../dist-electron/services/hostSystemControl.js");
const { resolveWinHelperExe } = require("../dist-electron/services/winHelper.js");

const isWindows = process.platform === "win32";

test("parseTaskPriorityFromXml: explicit value, implicit default and non-task output", () => {
  assert.equal(parseTaskPriorityFromXml("<Task><Settings><Priority>2</Priority></Settings></Task>"), 2);
  assert.equal(parseTaskPriorityFromXml("<Task><Settings><Enabled>true</Enabled></Settings></Task>"), 7);
  assert.equal(parseTaskPriorityFromXml("ERROR: Access is denied."), null);
  // UTF-16 output decoded as a single-byte code page keeps NUL bytes between characters.
  const nulSeparated = "<Settings><Priority>4</Priority></Settings>".split("").join("\u0000");
  assert.equal(parseTaskPriorityFromXml(nulSeparated), 4);
});

test("bootTaskNeedsPriorityUpgrade: only tasks below ABOVE_NORMAL are re-registered", () => {
  assert.equal(BOOT_TUNNEL_TASK_PRIORITY, 2);
  assert.equal(bootTaskNeedsPriorityUpgrade(7), true);
  assert.equal(bootTaskNeedsPriorityUpgrade(4), true);
  assert.equal(bootTaskNeedsPriorityUpgrade(2), false);
  assert.equal(bootTaskNeedsPriorityUpgrade(1), false);
  assert.equal(bootTaskNeedsPriorityUpgrade(null), false);
});

test("buildEasyTierBootTaskXml: starts the boot tunnel at ABOVE_NORMAL", () => {
  const xml = buildEasyTierBootTaskXml(
    "C:\\ProgramData\\SilkWarp\\easytier\\easytier-core.exe",
    "C:\\ProgramData\\SilkWarp\\easytier.toml",
    "C:\\ProgramData\\SilkWarp\\easytier",
  );
  assert.match(xml, /<Priority>2<\/Priority>/);
  assert.equal(parseTaskPriorityFromXml(xml), BOOT_TUNNEL_TASK_PRIORITY);
  assert.equal(bootTaskNeedsPriorityUpgrade(parseTaskPriorityFromXml(xml)), false);
});

test("parseScheduledTaskSettings: a legacy ONLOGON task gets Task Scheduler defaults and needs an upgrade", () => {
  const legacy = "<Task><Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy></Settings></Task>";
  const settings = parseScheduledTaskSettings(legacy);
  assert.deepEqual(settings, {
    priority: 7,
    disallowStartOnBatteries: true,
    stopOnBatteries: true,
    executionTimeLimit: "PT72H",
  });
  assert.equal(autoStartTaskNeedsUpgrade(settings), true);
  assert.equal(autoStartTaskNeedsUpgrade(null), false);
  assert.equal(parseScheduledTaskSettings("not a task"), null);
});

test("buildAutoStartTaskXml: escapes values and produces a task that needs no further upgrade", () => {
  const xml = buildAutoStartTaskXml("C:\\Apps\\R&D\\SilkWarp.exe", "WORKGROUP\\tester");
  assert.match(xml, /<LogonTrigger>/);
  assert.match(xml, /<RunLevel>HighestAvailable<\/RunLevel>/);
  assert.match(xml, /<UserId>WORKGROUP\\tester<\/UserId>/);
  assert.match(xml, /<Command>C:\\Apps\\R&amp;D\\SilkWarp\.exe<\/Command>/);
  const settings = parseScheduledTaskSettings(xml);
  assert.deepEqual(settings, {
    priority: AUTO_START_TASK_PRIORITY,
    disallowStartOnBatteries: false,
    stopOnBatteries: false,
    executionTimeLimit: "PT0S",
  });
  assert.equal(autoStartTaskNeedsUpgrade(settings), false);
});

test("parsePriorityMarker: reads the helper / PowerShell result marker", () => {
  assert.deepEqual(parsePriorityMarker("noise\r\n<<<SILKWARP_PRIORITY:raised=1,already=2,failed=0>>>\r\n"), {
    raised: 1,
    already: 2,
    failed: 0,
  });
  assert.equal(parsePriorityMarker("<<<SILKWARP_PRIORITY:INVALID>>>"), null);
  assert.equal(parsePriorityMarker(""), null);
});

test("buildRaisePriorityScript: targets the named process, only raises, and prints the marker", () => {
  const script = buildRaisePriorityScript("easytier-core", "abovenormal");
  assert.match(script, /Get-Process -Name 'easytier-core'/);
  assert.match(script, /-ge \$rank\['AboveNormal'\]/);
  assert.match(script, /SILKWARP_PRIORITY:raised=/);
});

test("raiseProcessPriorityByName: refuses names outside the allow-list", async () => {
  assert.deepEqual([...PRIORITY_BOOST_ALLOWED_NAMES], ["easytier-core", "apollo", "sunshine"]);
  assert.equal(await raiseProcessPriorityByName("explorer"), null);
  assert.equal(await raiseProcessPriorityByName("easytier-core-evil.exe"), null);
  assert.equal(await raiseProcessPriorityByName(""), null);
});

test("raiseProcessPriority: rejects invalid pids and never lowers a priority", () => {
  assert.equal(raiseProcessPriority(undefined), false);
  assert.equal(raiseProcessPriority(null), false);
  assert.equal(raiseProcessPriority(0), false);
  assert.equal(raiseProcessPriority(-5), false);
  assert.equal(raiseProcessPriority(1.5), false);
  if (isWindows) {
    const before = os.getPriority(process.pid);
    assert.equal(raiseProcessPriority(process.pid, os.constants.priority.PRIORITY_LOW), false);
    assert.equal(os.getPriority(process.pid), before);
  }
});

test("raiseProcessPriority: lifts a BELOW_NORMAL child to NORMAL once", { skip: !isWindows }, async () => {
  const child = spawn(process.execPath, ["-e", "setTimeout(() => {}, 10000)"], { stdio: "ignore", windowsHide: true });
  try {
    await new Promise((resolve, reject) => {
      child.once("spawn", resolve);
      child.once("error", reject);
    });
    os.setPriority(child.pid, os.constants.priority.PRIORITY_BELOW_NORMAL);
    assert.equal(os.getPriority(child.pid), os.constants.priority.PRIORITY_BELOW_NORMAL);
    assert.equal(raiseProcessPriority(child.pid, PRIORITY_NORMAL), true);
    assert.equal(os.getPriority(child.pid), PRIORITY_NORMAL);
    assert.equal(raiseProcessPriority(child.pid, PRIORITY_NORMAL), false);
  } finally {
    child.kill();
  }
});

test("native helper priority: rejects names outside the allow-list and unknown targets", { skip: !isWindows || !resolveWinHelperExe() }, () => {
  const exe = resolveWinHelperExe();
  for (const args of [
    ["priority", "explorer", "high"],
    ["priority", "easytier-core", "realtime"],
  ]) {
    const result = spawnSync(exe, args, { encoding: "utf8", windowsHide: true, timeout: 5000 });
    assert.equal(result.status, 2, `expected exit 2 for ${args.join(" ")}`);
    assert.match(result.stdout, /<<<SILKWARP_PRIORITY:INVALID>>>/);
  }
});
