/**
 * Invite codes give a new member everything the login screen needs in one pasteable string:
 * the control-plane address and the one-time invite token issued by the control plane.
 *
 *   SW1.<base64url of the UTF-8 control-plane URL>.<invite token>
 *
 * The token comes last, so a code cut short while copying either loses its token (not recognised)
 * or keeps only part of it (rejected by the server). It never silently points at another address.
 */

export const INVITE_DOWNLOAD_URL = "https://github.com/CleoCheng/silkwarp/releases/latest";

const CODE_PATTERN = /SW1\.([A-Za-z0-9_-]{8,2048})\.([A-Za-z0-9_-]{22,128})/g;
const TOKEN_PATTERN = /^[A-Za-z0-9_-]{22,128}$/;

export interface ParsedInvite {
  apiUrl: string;
  token: string;
}

/** Returns the address without trailing slashes, or null unless it is a plain http(s) URL. */
export function normalizeControlUrl(raw: string): string | null {
  const trimmed = String(raw ?? "").trim().replace(/\/+$/, "");
  if (!trimmed || /[\s?#]/.test(trimmed)) return null;
  let url: URL;
  try {
    url = new URL(trimmed);
  } catch {
    return null;
  }
  if (url.protocol !== "https:" && url.protocol !== "http:") return null;
  if (!url.hostname || url.username || url.password) return null;
  return trimmed;
}

export function encodeInviteCode(apiUrl: string, token: string): string {
  const url = normalizeControlUrl(apiUrl);
  if (!url) throw new Error("当前控制中心地址无效，无法生成邀请码。");
  if (!TOKEN_PATTERN.test(token)) throw new Error("控制中心返回的邀请令牌格式无效。");
  return `SW1.${Buffer.from(url, "utf8").toString("base64url")}.${token}`;
}

/** Finds an invite code anywhere in pasted text, such as the whole invite message. */
export function parseInviteCode(text: string): ParsedInvite | null {
  const raw = String(text ?? "");
  // Chat apps sometimes wrap long codes across lines; retry with all whitespace removed.
  for (const candidate of [raw, raw.replace(/\s+/g, "")]) {
    for (const match of candidate.matchAll(CODE_PATTERN)) {
      const apiUrl = normalizeControlUrl(Buffer.from(match[1], "base64url").toString("utf8"));
      if (apiUrl) return { apiUrl, token: match[2] };
    }
  }
  return null;
}

function formatLocalDateTime(iso: string): string {
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return iso;
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

/** The text an admin sends to the new member: download link, steps, code and expiry. */
export function formatInviteMessage(input: {
  code: string;
  username: string;
  displayName: string;
  expiresAt: string;
}): string {
  const who =
    input.displayName && input.displayName !== input.username
      ? `${input.displayName}（${input.username}）`
      : input.username;
  return [
    `邀请你加入 SilkWarp 远程桌面，账号：${who}`,
    `1. 下载并安装 SilkWarp：${INVITE_DOWNLOAD_URL}`,
    "2. 打开 SilkWarp，选择「邀请码加入」，粘贴这整条消息，再设置你自己的登录密码。",
    `邀请码：${input.code}`,
    `有效期至 ${formatLocalDateTime(input.expiresAt)}，只能使用一次。`,
  ].join("\n");
}
