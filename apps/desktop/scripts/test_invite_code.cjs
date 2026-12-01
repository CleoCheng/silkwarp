"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");

const {
  INVITE_DOWNLOAD_URL,
  encodeInviteCode,
  formatInviteMessage,
  normalizeControlUrl,
  parseInviteCode,
} = require("../dist-electron/services/inviteCode.js");

// Same shape as secrets.token_urlsafe(16) on the control plane.
const TOKEN = "AbCdEfGhIjKlMnOp-_StUv";
const API_URL = "https://silkwarp.example.com/silkwarp";
const EXPECTED = { apiUrl: API_URL, token: TOKEN };

function codeFor(url, token = TOKEN) {
  return `SW1.${Buffer.from(url, "utf8").toString("base64url")}.${token}`;
}

test("an invite code round-trips the control-plane address and token", () => {
  const code = encodeInviteCode(`${API_URL}/`, TOKEN);
  assert.equal(code, codeFor(API_URL));
  assert.deepEqual(parseInviteCode(code), EXPECTED);
});

test("the code is found inside the whole pasted invite message", () => {
  const code = encodeInviteCode(API_URL, TOKEN);
  const message = formatInviteMessage({
    code,
    username: "newbie",
    displayName: "新同学",
    expiresAt: "2030-01-02T03:04:05+00:00",
  });
  assert.ok(message.includes(`邀请码：${code}`));
  assert.ok(message.includes(INVITE_DOWNLOAD_URL));
  assert.ok(message.includes("新同学（newbie）"));
  assert.deepEqual(parseInviteCode(message), EXPECTED);
  assert.deepEqual(parseInviteCode(`  ${code}。\r\n`), EXPECTED);
});

test("a code wrapped across lines by a chat app still parses", () => {
  const code = encodeInviteCode(API_URL, TOKEN);
  for (const cut of [10, 30, code.length - 5]) {
    assert.deepEqual(parseInviteCode(`${code.slice(0, cut)}\n${code.slice(cut)}`), EXPECTED);
  }
});

test("truncated, empty and foreign codes are rejected", () => {
  const code = encodeInviteCode(API_URL, TOKEN);
  assert.equal(parseInviteCode(code.slice(0, -1)), null);
  assert.equal(parseInviteCode(code.slice(0, code.lastIndexOf("."))), null);
  assert.equal(parseInviteCode(""), null);
  assert.equal(parseInviteCode("SW1. 不是邀请码"), null);
  assert.equal(parseInviteCode(codeFor("javascript:alert(1)")), null);
  assert.equal(parseInviteCode(codeFor("file:///C:/Windows/System32")), null);
  assert.equal(parseInviteCode(codeFor("https://user:pass@silkwarp.example.com")), null);
});

test("an invalid candidate does not hide a valid code later in the text", () => {
  const text = `${codeFor("ftp://silkwarp.example.com")} ${codeFor(API_URL)}`;
  assert.deepEqual(parseInviteCode(text), EXPECTED);
});

test("control-plane addresses must be plain http(s) URLs", () => {
  assert.equal(normalizeControlUrl(" https://silkwarp.example.com/silkwarp// "), API_URL);
  assert.equal(normalizeControlUrl("http://localhost:18800"), "http://localhost:18800");
  assert.equal(normalizeControlUrl("https://silkwarp.example.com/?a=1"), null);
  assert.equal(normalizeControlUrl("https://silkwarp.example.com/#x"), null);
  assert.equal(normalizeControlUrl("ftp://silkwarp.example.com"), null);
  assert.equal(normalizeControlUrl("silkwarp.example.com"), null);
  assert.throws(() => encodeInviteCode("ftp://silkwarp.example.com", TOKEN));
  assert.throws(() => encodeInviteCode(API_URL, "too-short"));
});

test("the message names the account once when the display name equals the username", () => {
  const message = formatInviteMessage({ code: codeFor(API_URL), username: "zhang", displayName: "zhang", expiresAt: "bad-date" });
  assert.ok(message.includes("账号：zhang\n"));
  assert.ok(message.includes("有效期至 bad-date"));
});
