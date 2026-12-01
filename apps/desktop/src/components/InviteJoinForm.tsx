import { useEffect, useRef, useState } from "react";
import { Lock } from "lucide-react";
import type { InvitePreview } from "../../electron/types";

interface InviteJoinFormProps {
  onInspect: (text: string) => Promise<InvitePreview | null>;
  onRedeem: (args: { text: string; password: string }) => Promise<void>;
}

type InviteStatus = "idle" | "checking" | "ready" | "unrecognized" | "error";

const INPUT_CLASS =
  "w-full rounded-xl border border-edge bg-panelHover pl-9 pr-3 py-2.5 text-sm text-slate-100 placeholder:text-slate-500";

function errorText(err: unknown, fallback: string): string {
  const raw = err instanceof Error ? err.message : String(err ?? "");
  // ipcRenderer.invoke prefixes handler errors with "Error invoking remote method '<channel>': Error: ".
  return raw.replace(/^Error invoking remote method '[^']*':\s*(Error:\s*)?/, "") || fallback;
}

function hostOf(apiUrl: string): string {
  try {
    return new URL(apiUrl).host;
  } catch {
    return apiUrl;
  }
}

export function InviteJoinForm({ onInspect, onRedeem }: InviteJoinFormProps) {
  const [text, setText] = useState("");
  const [status, setStatus] = useState<InviteStatus>("idle");
  const [statusError, setStatusError] = useState("");
  const [invite, setInvite] = useState<InvitePreview | null>(null);
  const [password, setPassword] = useState("");
  const [confirm, setConfirm] = useState("");
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(false);
  const inspectRef = useRef(onInspect);
  inspectRef.current = onInspect;

  // Look the invite up shortly after the user pastes or stops typing.
  useEffect(() => {
    const trimmed = text.trim();
    setInvite(null);
    setStatusError("");
    if (!trimmed) {
      setStatus("idle");
      return;
    }
    setStatus("checking");
    let cancelled = false;
    const timer = window.setTimeout(() => {
      inspectRef
        .current(trimmed)
        .then((info) => {
          if (cancelled) return;
          setInvite(info);
          setStatus(info ? "ready" : "unrecognized");
        })
        .catch((err) => {
          if (cancelled) return;
          setStatus("error");
          setStatusError(errorText(err, "无法连接控制中心，请检查网络后重试"));
        });
    }, 350);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [text]);

  async function handleSubmit(e: React.FormEvent) {
    e.preventDefault();
    if (!invite) return;
    if (password.length < 6) {
      setError("密码至少需要 6 位");
      return;
    }
    if (password !== confirm) {
      setError("两次输入的密码不一致");
      return;
    }
    setError("");
    setLoading(true);
    try {
      await onRedeem({ text, password });
    } catch (err) {
      setError(errorText(err, "加入失败，请检查网络后重试"));
    } finally {
      setLoading(false);
    }
  }

  const account =
    invite && invite.display_name && invite.display_name !== invite.username
      ? `${invite.display_name}（${invite.username}）`
      : (invite?.username ?? "");

  return (
    <form onSubmit={handleSubmit} className="space-y-4">
      {error && (
        <div className="rounded-xl border border-red-500/40 bg-red-500/10 px-3.5 py-2.5 text-xs text-red-200">{error}</div>
      )}

      <div>
        <label className="block text-xs font-medium text-slate-300 mb-1.5" htmlFor="sw-invite">
          邀请码
        </label>
        <textarea
          id="sw-invite"
          rows={3}
          value={text}
          onChange={(e) => setText(e.target.value)}
          placeholder="粘贴管理员发给你的整条邀请消息，或以 SW1. 开头的邀请码"
          className="w-full resize-none rounded-xl border border-edge bg-panelHover px-3 py-2.5 font-mono text-xs text-slate-100 placeholder:font-sans placeholder:text-slate-500"
        />
        {status === "checking" && <p className="mt-1.5 text-[11px] text-slate-400">正在识别邀请码...</p>}
        {status === "unrecognized" && (
          <p className="mt-1.5 text-[11px] text-amber-300">未识别到邀请码，请粘贴完整的邀请消息。</p>
        )}
        {status === "error" && <p className="mt-1.5 text-[11px] text-red-300">{statusError}</p>}
      </div>

      {invite && (
        <div className="rounded-xl border border-sky-500/30 bg-sky-500/10 px-3.5 py-2.5 text-xs text-slate-200 space-y-1">
          <div>
            账号：<strong>{account}</strong>
          </div>
          <div>
            控制中心：<span className="font-mono">{hostOf(invite.apiUrl)}</span>
          </div>
          <div className="text-[11px] text-slate-400">
            有效期至 {new Date(invite.expires_at).toLocaleString()}，只能使用一次。请确认邀请来自你信任的管理员；加入后在其他电脑上用这个账号和密码登录。
          </div>
        </div>
      )}

      <div className="relative">
        <Lock className="w-4 h-4 text-slate-400 absolute left-3 top-1/2 -translate-y-1/2" />
        <input
          type="password"
          required
          minLength={6}
          autoComplete="new-password"
          value={password}
          onChange={(e) => setPassword(e.target.value)}
          placeholder="设置登录密码（至少 6 位）"
          className={INPUT_CLASS}
        />
      </div>
      <div className="relative">
        <Lock className="w-4 h-4 text-slate-400 absolute left-3 top-1/2 -translate-y-1/2" />
        <input
          type="password"
          required
          minLength={6}
          autoComplete="new-password"
          value={confirm}
          onChange={(e) => setConfirm(e.target.value)}
          placeholder="再次输入密码"
          className={INPUT_CLASS}
        />
      </div>

      <button
        type="submit"
        disabled={loading || !invite}
        className="w-full rounded-xl bg-gradient-to-r from-sky-400 to-blue-500 py-2.5 text-sm font-bold text-slate-950 hover:opacity-95 transition-opacity disabled:opacity-50"
      >
        {loading ? "正在加入并下发配置..." : "设置密码并加入"}
      </button>
    </form>
  );
}
