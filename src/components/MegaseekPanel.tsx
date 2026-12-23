import { useCallback, useEffect, useRef, useState } from "react";
import * as api from "../api";
import type {
  MegaSeekAccount,
  MegaSeekLoginPoll,
  MegaSeekState,
  MegaSeekUsageDay,
} from "../types";

/**
 * MegaSeek（megaseek.dev）面板。
 *
 * - 应用内 WebView 登录（邮箱 + 密码 + Turnstile），把 ms_session 会话 cookie 存成账号 profile；
 * - 用控制台同源接口展示今日剩余 Token（每日 100M 免费额度，UTC 00:00 / 北京时间 08:00 重置）、
 *   限速与近 14 天用量；
 * - 支持在服务端生成一次性明文 API Key（msk-，每账号仅一个）或粘贴已有 Key，只存本机 0600 文件；
 * - 把唯一免费模型 deepseek-v4.1-flash（200K 上下文）配置到 WorkBuddy（直连 api.megaseek.dev/v1）。
 */

const LOGIN_POLL_MS = 1500;
const AUTO_REFRESH_MS = 60000;
const DASHBOARD_URL = "https://megaseek.dev/dashboard";
/** 与后端 mega 免费档口径一致（控制台未返回时兜底）。 */
const FALLBACK_DAILY_TOKENS = 100_000_000;

function formatTokens(value: number | null | undefined): string {
  if (typeof value !== "number" || !Number.isFinite(value)) return "—";
  return Math.round(value).toLocaleString("zh-CN");
}

function formatTime(ms: number): string {
  if (!ms) return "—";
  const date = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${date.getMonth() + 1}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

/** Unix 秒 → 本地 `MM-DD HH:mm`。 */
function formatReset(unixSeconds: number): string {
  if (!unixSeconds) return "—";
  const date = new Date(unixSeconds * 1000);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${date.getMonth() + 1}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

interface UsageBar {
  day: string;
  label: string;
  input: number;
  output: number;
  total: number;
}

/** 近 14 个 UTC 日的用量柱：控制台只返回有流量的日子，这里按 reset_at 补零。 */
function buildSeries(usage: MegaSeekUsageDay[], resetAt: number): UsageBar[] {
  const byDay = new Map<string, MegaSeekUsageDay>();
  for (const row of usage) {
    if (row.day) byDay.set(row.day, row);
  }
  const days: string[] = [];
  if (resetAt > 0) {
    // reset_at 是下一次重置时刻（当前 UTC 日结束），当前 UTC 日起点 = reset_at - 86400。
    for (let i = 13; i >= 0; i -= 1) {
      const stamp = (resetAt - 86400 - i * 86400) * 1000;
      days.push(new Date(stamp).toISOString().slice(0, 10));
    }
  } else {
    for (const day of Array.from(byDay.keys()).sort()) days.push(day);
  }
  return days.slice(-14).map((day) => {
    const row = byDay.get(day);
    const input = row?.promptTokens ?? 0;
    const output = row?.completionTokens ?? 0;
    return { day, label: day.slice(5), input, output, total: input + output };
  });
}

function accountTitle(account: MegaSeekAccount): string {
  return account.email || account.id;
}

function Stat({ label, value }: { label: string; value: string }) {
  return (
    <div style={{ flex: 1, minWidth: 0, textAlign: "center" }}>
      <div style={{ fontSize: 18, fontWeight: 600, fontVariantNumeric: "tabular-nums" }}>{value}</div>
      <div className="row-hint" style={{ maxWidth: "none" }}>
        {label}
      </div>
    </div>
  );
}

export default function MegaseekPanel({
  active,
  onError,
}: {
  active: boolean;
  onError: (text: string) => void;
}) {
  const [state, setState] = useState<MegaSeekState | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [login, setLogin] = useState(false);
  const [confirmRemove, setConfirmRemove] = useState<string | null>(null);
  const [keyDraft, setKeyDraft] = useState("");
  const [showKey, setShowKey] = useState(false);

  const stateRef = useRef(state);
  stateRef.current = state;
  const loginActiveRef = useRef(false);

  // 切换当前账号后清掉没保存的 Key 输入，避免把上一个账号的草稿存到新账号名下。
  const activeId = state?.activeId ?? "";
  useEffect(() => {
    setKeyDraft("");
    setShowKey(false);
  }, [activeId]);

  const refreshActive = useCallback(
    async (accountId?: string, silent = false) => {
      if (!silent) setBusy("refresh");
      try {
        const next = await api.megaseekRefresh(accountId ?? stateRef.current?.activeId ?? undefined);
        setState(next);
      } catch (error) {
        if (!silent) onError(String(error));
      } finally {
        if (!silent) setBusy(null);
      }
    },
    [onError],
  );

  // 进入页面：先读本地账号，再静默拉一次当前账号的数据。
  useEffect(() => {
    if (!active) return;
    let cancelled = false;
    void (async () => {
      try {
        const next = await api.megaseekState();
        if (cancelled) return;
        setState(next);
        if (next.activeId) {
          try {
            const refreshed = await api.megaseekRefresh(next.activeId);
            if (!cancelled) setState(refreshed);
          } catch {
            /* 拉数据失败留给面板里的状态显示，不打断进入页面 */
          }
        }
      } catch (error) {
        if (!cancelled) onError(String(error));
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [active, onError]);

  // 页面停留期间定时静默刷新当前账号额度与用量。
  useEffect(() => {
    if (!active) return;
    const timer = window.setInterval(() => {
      const id = stateRef.current?.activeId;
      if (!id) return;
      void api
        .megaseekRefresh(id)
        .then((next) => setState(next))
        .catch(() => undefined);
    }, AUTO_REFRESH_MS);
    return () => window.clearInterval(timer);
  }, [active]);

  // 离开页面时若登录窗口还开着就顺手关掉，避免留下孤儿窗口。
  useEffect(
    () => () => {
      if (loginActiveRef.current) {
        loginActiveRef.current = false;
        void api.megaseekLoginCancel().catch(() => undefined);
      }
    },
    [],
  );

  // 登录轮询：主进程拿到 ms_session 且 /api/customer/me 可读后会保存账号并返回最新 state。
  useEffect(() => {
    if (!login) return;
    let cancelled = false;
    let inflight = false;
    const tick = async () => {
      if (inflight) return;
      inflight = true;
      try {
        const result: MegaSeekLoginPoll = await api.megaseekLoginPoll();
        if (cancelled) return;
        if (!result.done) return;
        loginActiveRef.current = false;
        setLogin(false);
        if (result.status === "ok") {
          if (result.state) setState(result.state);
          setNotice("登录成功，账号已加入列表。");
          // 账号已保存，额度与用量随后静默刷新，不阻塞账号先出现在列表里。
          void refreshActive(result.state?.activeId || undefined, true);
        } else if (result.status === "cancelled") {
          setNotice("登录窗口已关闭，未保存账号。");
        } else {
          setNotice(result.error || "登录失败");
        }
      } catch (error) {
        if (!cancelled) onError(String(error));
      } finally {
        inflight = false;
      }
    };
    void tick();
    const timer = window.setInterval(() => void tick(), LOGIN_POLL_MS);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [login, onError, refreshActive]);

  async function startLogin() {
    setBusy("login");
    setNotice(null);
    setConfirmRemove(null);
    try {
      await api.megaseekLoginStart();
      loginActiveRef.current = true;
      setLogin(true);
      setNotice("登录窗口已打开，请在窗口里完成邮箱登录与人机验证。");
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function cancelLogin() {
    loginActiveRef.current = false;
    setLogin(false);
    try {
      await api.megaseekLoginCancel();
    } catch {
      /* 窗口可能已被用户关掉 */
    }
    setNotice("已取消登录。");
  }

  async function switchTo(accountId: string) {
    setBusy(`switch:${accountId}`);
    setNotice(null);
    try {
      const next = await api.megaseekSwitch(accountId);
      setState(next);
      await refreshActive(accountId, true);
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function removeAccount(accountId: string) {
    if (confirmRemove !== accountId) {
      setConfirmRemove(accountId);
      return;
    }
    setBusy(`remove:${accountId}`);
    setConfirmRemove(null);
    try {
      const next = await api.megaseekRemove(accountId);
      setState(next);
      setNotice("已删除这个账号在本机保存的登录态与 API Key。");
      if (next.activeId) await refreshActive(next.activeId, true);
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function saveKey(accountId: string) {
    const value = keyDraft.trim();
    if (!value) return;
    setBusy("key:save");
    setNotice(null);
    try {
      const result = await api.megaseekSetApiKey(accountId, value);
      setState(result.state);
      if (result.ok) {
        setKeyDraft("");
        setShowKey(false);
        setNotice(result.message);
      } else {
        onError(result.message);
      }
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function clearKey(accountId: string) {
    setBusy("key:clear");
    setNotice(null);
    try {
      const result = await api.megaseekSetApiKey(accountId, "");
      setState(result.state);
      if (result.ok) setNotice(result.message);
      else onError(result.message);
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function createKey(accountId: string) {
    setBusy("key:create");
    setNotice(null);
    try {
      const result = await api.megaseekCreateKey(accountId);
      setState(result.state);
      if (result.ok) setNotice(result.message);
      else onError(result.message);
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function testKey(accountId: string) {
    setBusy("key:test");
    setNotice(null);
    try {
      const result = await api.megaseekTestKey(accountId);
      setState(result.state);
      if (result.ok) setNotice(result.message);
      else onError(result.message);
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function configureModel(modelId: string, enabled: boolean) {
    setBusy(`model:${modelId}`);
    setNotice(null);
    try {
      const result = await api.megaseekConfigModel(modelId, enabled);
      setState(result.state);
      if (result.ok) setNotice(result.message);
      else onError(result.message);
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function copyText(text: string, label: string) {
    if (!text) return;
    let copied = false;
    try {
      if (navigator.clipboard?.writeText) {
        await navigator.clipboard.writeText(text);
        copied = true;
      }
    } catch {
      copied = false;
    }
    if (!copied) {
      const area = document.createElement("textarea");
      area.value = text;
      area.style.position = "fixed";
      area.style.opacity = "0";
      document.body.appendChild(area);
      area.select();
      try {
        copied = document.execCommand("copy");
      } catch {
        copied = false;
      }
      document.body.removeChild(area);
    }
    setNotice(copied ? `${label}已复制。` : `${label}复制失败，请手动选中复制。`);
  }

  const accounts = state?.accounts ?? [];
  const activeAccount = accounts.find((item) => item.active) ?? null;
  const snapshot = activeAccount?.snapshot ?? null;
  const limits = snapshot?.limits ?? null;
  const quota = snapshot?.quota ?? null;
  const serverKey = snapshot?.keys?.[0] ?? null;
  const models = state?.models ?? [];
  const model = models[0] ?? null;
  const activeHasKey = Boolean(activeAccount?.hasApiKey);

  const daily = limits?.dailyTokens && limits.dailyTokens > 0 ? limits.dailyTokens : FALLBACK_DAILY_TOKENS;
  const used = quota?.used ?? 0;
  const remaining = Math.max(0, daily - used);
  const remainingPct = Math.max(0, Math.min(100, (remaining / daily) * 100));
  const series = snapshot ? buildSeries(snapshot.usage ?? [], quota?.resetAt ?? 0) : [];
  const seriesMax = Math.max(1, ...series.map((item) => item.total));
  const seriesTotal = series.reduce((sum, item) => sum + item.total, 0);

  return (
    <>
      <div className="ferry-head">
        <div>
          <div className="ferry-title">MegaSeek</div>
          <div className="ferry-sub">
            每日 100M Token 免费额度（UTC 00:00 / 北京时间 08:00 重置）：应用内登录 megaseek.dev
            保存账号 profile（ms_session cookie + API Key 只存本机），看今日剩余与近 14 天用量；
            并把唯一免费模型 deepseek-v4.1-flash（200K 上下文）配置到 WorkBuddy。
          </div>
        </div>
        <div className="ferry-actions">
          {accounts.length > 0 && (
            <button
              className="btn"
              disabled={busy === "refresh" || login}
              onClick={() => void refreshActive(undefined, false)}
            >
              {busy === "refresh" ? "刷新中…" : "刷新"}
            </button>
          )}
          <button
            className="btn primary"
            disabled={busy === "login" || login}
            onClick={() => void startLogin()}
          >
            {busy === "login" ? "打开中…" : accounts.length > 0 ? "添加账号" : "登录账号"}
          </button>
        </div>
      </div>

      {notice && <div className="ferry-note">{notice}</div>}

      {login && (
        <div className="panel settings">
          <div className="row">
            <div style={{ flex: 1, minWidth: 0 }}>
              <div className="row-label">等待登录窗口里完成登录</div>
              <div className="row-hint">
                已打开应用内登录窗口（megaseek.dev/login）。在窗口里用邮箱 + 密码登录并完成
                Turnstile 人机验证，登录成功后窗口会自动关闭并把这个账号加入列表，不需要手动复制 cookie。
              </div>
            </div>
            <button className="btn sm ghost" onClick={() => void cancelLogin()}>
              取消
            </button>
          </div>
        </div>
      )}

      {!state ? (
        <div className="panel settings">
          <div className="row">
            <div className="row-hint">正在读取账号…</div>
          </div>
        </div>
      ) : accounts.length === 0 ? (
        <div className="empty">
          <div className="big">还没有登录 MegaSeek</div>
          <div className="hint">
            点「登录账号」会弹出应用内登录窗口（megaseek.dev/login）。登录后这里显示今日剩余 Token、
            近 14 天用量与 API Key 状态；可以一键生成或粘贴 msk- Key，并把唯一免费模型
            deepseek-v4.1-flash（200K 上下文）配置到 WorkBuddy。免绑卡，每日 100M Token 免费额度。
          </div>
          <div style={{ marginTop: 16 }}>
            <button
              className="btn primary"
              disabled={busy === "login" || login}
              onClick={() => void startLogin()}
            >
              {busy === "login" ? "打开中…" : "登录 MegaSeek 账号"}
            </button>
          </div>
        </div>
      ) : (
        <>
          <div className="section-head">
            <h2>账号</h2>
            <span className="sub">{accounts.length} 个</span>
          </div>
          <div className="panel settings">
            {accounts.map((account) => {
              const statusHint =
                account.status === "unauthorized"
                  ? account.hasApiKey
                    ? "登录信息已过期（不影响 API Key 使用）"
                    : "登录态已过期，需要重新登录"
                  : account.status === "error"
                    ? `刷新失败：${account.error || "未知错误"}`
                    : account.snapshot
                      ? `更新于 ${formatTime(account.snapshot.fetchedAt)}`
                      : "还没拉到数据，点右上角「刷新」";
              const isBusy = busy === `switch:${account.id}` || busy === `remove:${account.id}`;
              return (
                <div className="row" key={account.id}>
                  <button
                    className="acct-radio"
                    data-on={account.active}
                    disabled={isBusy}
                    aria-label={account.active ? "当前账号" : "切换到这个账号"}
                    onClick={() => !account.active && void switchTo(account.id)}
                  />
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div
                      className="row-label"
                      style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}
                    >
                      {accountTitle(account)}
                    </div>
                    <div className="row-hint">{statusHint}</div>
                  </div>
                  {account.active && <span className="pill on">使用中</span>}
                  <span className={`pill${account.hasApiKey ? " ok" : ""}`}>
                    {account.hasApiKey ? "已存 Key" : "未存 Key"}
                  </span>
                  {account.status === "unauthorized" && !account.hasApiKey && (
                    <span className="pill danger">需重新登录</span>
                  )}
                  <button
                    className={`btn sm${confirmRemove === account.id ? " primary" : " ghost"}`}
                    disabled={isBusy}
                    title="只删除本机保存的登录 cookie 与 API Key，不影响 megaseek.dev 账号"
                    onClick={() => void removeAccount(account.id)}
                  >
                    {busy === `remove:${account.id}`
                      ? "删除中…"
                      : confirmRemove === account.id
                        ? "确认删除"
                        : "删除"}
                  </button>
                </div>
              );
            })}
            <div className="row">
              <div className="row-hint" style={{ flex: 1 }}>
                点账号左侧圆点切换当前查看的账号；删除只清本机保存的登录 cookie 与该账号的 API Key，
                不影响 megaseek.dev 上的账号（服务端已生成的 Key 仍保留，但明文无法再次读取）。
                WorkBuddy 里已配置的 MegaSeek 条目会跟着当前账号的 Key 走。
              </div>
              {confirmRemove && (
                <button className="btn sm ghost" onClick={() => setConfirmRemove(null)}>
                  取消
                </button>
              )}
            </div>
          </div>

          {activeAccount && (
            <>
              <div className="section-head">
                <h2>API Key</h2>
                <span className="sub">当前账号：{accountTitle(activeAccount)}</span>
              </div>
              <div className="panel settings">
                <div className="fh-block">
                  <div className="fh-block-head">
                    <div className="row-label">MegaSeek API Key（msk-…）</div>
                    <div className="row-hint">
                      每个账号只能有一个 API Key，明文只在创建时显示一次。可以用下面「生成 API Key」
                      让本应用在服务端创建并立刻保存，也可以粘贴你已有的 Key。Key 与登录 cookie
                      存在同一个本机文件（~/.wb-checkin/megaseek-accounts.json，权限 0600），
                      页面只显示掩码；配置模型时会写进 WorkBuddy 的模型条目。
                    </div>
                  </div>

                  {!activeHasKey && (
                    <div className="row">
                      <div style={{ flex: 1, minWidth: 0 }}>
                        <div className="row-label">
                          {serverKey ? "服务端已有 Key，明文无法再次读取" : "生成 API Key"}
                        </div>
                        <div className="row-hint">
                          {serverKey
                            ? `服务端已有一个 Key（前缀 ${serverKey.prefix || "msk-…"}…）。请粘贴你保存的 Key；要重新生成，先到 megaseek.dev 控制台删除旧 Key，再回来点「生成 API Key」。`
                            : "在服务端创建该账号唯一的 API Key；明文只返回一次，本应用会立刻存进本机 0600 文件，之后只显示掩码。"}
                        </div>
                      </div>
                      <button
                        className="btn sm primary"
                        disabled={busy === "key:create" || Boolean(serverKey) || login}
                        onClick={() => void createKey(activeAccount.id)}
                      >
                        {busy === "key:create" ? "生成中…" : "生成 API Key"}
                      </button>
                    </div>
                  )}

                  <div className="field">
                    <input
                      className="fh-mono"
                      type={showKey ? "text" : "password"}
                      autoComplete="off"
                      spellCheck={false}
                      placeholder={
                        activeAccount.hasApiKey
                          ? `已保存：${activeAccount.apiKeyMask}（粘贴新 Key 可替换）`
                          : "粘贴 msk-… API Key"
                      }
                      value={keyDraft}
                      onChange={(event) => setKeyDraft(event.target.value)}
                    />
                  </div>
                  <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
                    <div className="row-hint" style={{ flex: 1, minWidth: 160 }}>
                      {activeAccount.hasApiKey
                        ? `本机已保存 ${activeAccount.apiKeyMask}${
                            serverKey?.prefix ? ` · 服务端 Key 前缀 ${serverKey.prefix}…` : ""
                          }`
                        : "还没有保存 API Key；保存后才能把模型配置到 WorkBuddy。"}
                    </div>
                    <button className="btn sm ghost" onClick={() => setShowKey((value) => !value)}>
                      {showKey ? "隐藏" : "显示"}
                    </button>
                    {activeAccount.hasApiKey && (
                      <>
                        <button
                          className="btn sm ghost"
                          disabled={busy === "key:test"}
                          title="调 GET /v1/models 校验 Key 是否有效（不消耗 Token）"
                          onClick={() => void testKey(activeAccount.id)}
                        >
                          {busy === "key:test" ? "测试中…" : "测试 Key"}
                        </button>
                        <button
                          className="btn sm ghost"
                          disabled={busy === "key:clear"}
                          title="清除本机保存的 API Key；WorkBuddy 里的 MegaSeek 模型条目会一并移除"
                          onClick={() => void clearKey(activeAccount.id)}
                        >
                          {busy === "key:clear" ? "清除中…" : "清除"}
                        </button>
                      </>
                    )}
                    <button
                      className="btn sm primary"
                      disabled={busy === "key:save" || !keyDraft.trim()}
                      onClick={() => void saveKey(activeAccount.id)}
                    >
                      {busy === "key:save" ? "保存中…" : activeAccount.hasApiKey ? "更新 API Key" : "保存 API Key"}
                    </button>
                  </div>
                  <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
                    <div
                      className="row-hint"
                      style={{ flex: 1, minWidth: 160, userSelect: "all", wordBreak: "break-all" }}
                    >
                      控制台（查看 / 删除 Key）：{DASHBOARD_URL}
                    </div>
                    <button
                      className="btn sm ghost"
                      onClick={() => void copyText(DASHBOARD_URL, "控制台地址")}
                    >
                      复制地址
                    </button>
                  </div>
                </div>
              </div>
            </>
          )}

          <div className="section-head">
            <h2>今日额度</h2>
            <span className="sub">
              {activeAccount?.status === "unauthorized"
                ? activeHasKey
                  ? "登录信息已过期 · 显示上次快照"
                  : "登录态已过期"
                : snapshot
                  ? `更新于 ${formatTime(snapshot.fetchedAt)}`
                  : "尚未刷新"}
            </span>
          </div>
          <div className="panel settings">
            {activeAccount?.status === "unauthorized" && !activeHasKey && (
              <div className="row">
                <div style={{ flex: 1, minWidth: 0 }}>
                  <div className="row-label">登录态已失效</div>
                  <div className="row-hint">{activeAccount.error || "请重新登录这个账号"}</div>
                </div>
                <button
                  className="btn sm primary"
                  disabled={busy === "login" || login}
                  onClick={() => void startLogin()}
                >
                  重新登录
                </button>
              </div>
            )}
            {activeAccount?.status === "unauthorized" && activeHasKey && (
              <div className="row">
                <div style={{ flex: 1, minWidth: 0 }}>
                  <div className="row-label">登录信息已过期（不影响 API Key 使用）</div>
                  <div className="row-hint">
                    已保存的 API Key 仍可正常调用模型；重新登录后恢复额度与用量显示。
                  </div>
                </div>
                <button
                  className="btn sm ghost"
                  disabled={busy === "login" || login}
                  onClick={() => void startLogin()}
                >
                  重新登录
                </button>
              </div>
            )}

            {snapshot ? (
              <>
                <div className="row">
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div className="row-label">今日剩余 Token</div>
                    <div className="row-hint">
                      {formatTokens(remaining)} / {formatTokens(daily)}
                      {` · 剩余 ${remainingPct.toFixed(1)}%`}
                      {quota?.resetAt ? ` · ${formatReset(quota.resetAt)} 重置（UTC 00:00）` : ""}
                    </div>
                    <div
                      style={{
                        height: 6,
                        borderRadius: 3,
                        marginTop: 8,
                        background: "rgba(127,127,127,.22)",
                        overflow: "hidden",
                      }}
                    >
                      <div
                        style={{
                          height: "100%",
                          width: `${remainingPct}%`,
                          background: "var(--accent)",
                        }}
                      />
                    </div>
                  </div>
                  <div style={{ textAlign: "right", flex: "none" }}>
                    <div style={{ fontSize: 26, fontWeight: 700, fontVariantNumeric: "tabular-nums" }}>
                      {formatTokens(remaining)}
                    </div>
                    <div className="row-hint">剩余 / 每日上限 {formatTokens(daily)}</div>
                  </div>
                </div>
                <div className="row" style={{ alignItems: "stretch" }}>
                  <Stat label="今日已用" value={formatTokens(used)} />
                  <Stat label="每日上限" value={formatTokens(daily)} />
                  <Stat label="重置时间" value={quota?.resetAt ? formatReset(quota.resetAt) : "—"} />
                </div>
                <div className="row">
                  <div className="row-hint" style={{ maxWidth: "none" }}>
                    套餐 {snapshot.planId || "free"}
                    {limits ? ` · 限速 ${limits.rpm} 次/分钟 / ${limits.concurrency} 并发` : ""}
                    {` · 上下文 ${formatTokens(limits?.contextTokens || model?.maxInputTokens || 200000)} tokens`}
                    {" · 免费额度 UTC 00:00（北京时间 08:00）重置，输入输出合并计量"}
                  </div>
                </div>
                {snapshot.warnings?.length ? (
                  <div className="row">
                    <div className="row-hint" style={{ maxWidth: "none" }}>
                      {snapshot.warnings.join("；")}
                    </div>
                  </div>
                ) : null}
              </>
            ) : activeAccount?.status !== "unauthorized" ? (
              <div className="row">
                <div style={{ flex: 1, minWidth: 0 }}>
                  <div className="row-label">
                    {activeAccount?.status === "error" ? "额度读取失败" : "还没有额度数据"}
                  </div>
                  <div className="row-hint">
                    {activeAccount?.status === "error"
                      ? activeAccount.error || "网络或接口异常，点右上角「刷新」重试"
                      : "点右上角「刷新」拉取当前账号的今日额度与用量。"}
                  </div>
                </div>
                <button
                  className="btn sm"
                  disabled={busy === "refresh"}
                  onClick={() => void refreshActive(undefined, false)}
                >
                  {busy === "refresh" ? "刷新中…" : "刷新"}
                </button>
              </div>
            ) : null}
          </div>

          {snapshot && (
            <>
              <div className="section-head">
                <h2>近 14 天用量</h2>
                <span className="sub">输入 / 输出 Token · UTC 日</span>
              </div>
              <div className="panel settings">
                {seriesTotal > 0 ? (
                  <>
                    <div className="ms-bars" aria-label="近 14 天 Token 用量">
                      {series.map((item) => {
                        const inPct = (item.input / seriesMax) * 100;
                        const outPct = (item.output / seriesMax) * 100;
                        return (
                          <div
                            className="ms-bar-col"
                            key={item.day}
                            title={`${item.day} · 输入 ${formatTokens(item.input)} · 输出 ${formatTokens(item.output)} · 合计 ${formatTokens(item.total)}`}
                          >
                            <div className="ms-bar-stack">
                              <div className="ms-bar-out" style={{ height: `${outPct}%` }} />
                              <div className="ms-bar-in" style={{ height: `${inPct}%` }} />
                            </div>
                          </div>
                        );
                      })}
                    </div>
                    <div className="ms-bar-axis">
                      {series.map((item, index) => (
                        <span key={item.day}>
                          {index % 4 === 0 || index === series.length - 1 ? item.label : ""}
                        </span>
                      ))}
                    </div>
                    <div className="row">
                      <div className="row-hint" style={{ maxWidth: "none" }}>
                        近 14 天合计 {formatTokens(seriesTotal)} tokens；深色为输入、浅色为输出，悬停柱条看当日明细。
                      </div>
                    </div>
                  </>
                ) : (
                  <div className="row">
                    <div className="row-hint">还没有 Token 用量记录（控制台只返回有流量的日子）。</div>
                  </div>
                )}
              </div>
            </>
          )}

          <div className="section-head">
            <h2>模型</h2>
            <span className="sub">
              {model?.configured ? "已配置到 WorkBuddy" : "1 个 · 尚未配置到 WorkBuddy"}
            </span>
          </div>
          <div className="panel settings">
            {model ? (
              <div className="row">
                <div style={{ flex: 1, minWidth: 0 }}>
                  <div
                    className="row-label"
                    style={{ display: "flex", alignItems: "center", gap: 6, flexWrap: "wrap" }}
                  >
                    <span style={{ fontFamily: "ui-monospace, SFMono-Regular, Menlo, monospace" }}>
                      {model.id}
                    </span>
                    {model.vendor && <span className="pill">{model.vendor}</span>}
                    <span className="pill ok">免费 · 100M/天</span>
                    <span className="pill">{formatTokens(model.maxInputTokens)} 上下文</span>
                    {model.configured && <span className="pill ok">已配置</span>}
                  </div>
                  <div className="row-hint">
                    端点 https://api.megaseek.dev/v1/chat/completions · 每日 {formatTokens(model.dailyTokens)}{" "}
                    Token · {model.rpm} RPM / {model.concurrency} 并发 · OpenAI 兼容 · 输入输出合并计量
                  </div>
                  {!activeHasKey && (
                    <div className="row-hint">
                      当前账号还没有保存 API Key：先在「API Key」区生成或粘贴保存，才能配置模型。
                    </div>
                  )}
                </div>
                <button
                  className={`btn sm${model.configured ? " ghost" : ""}`}
                  disabled={busy === `model:${model.id}` || (!model.configured && !activeHasKey)}
                  onClick={() => void configureModel(model.id, !model.configured)}
                >
                  {busy === `model:${model.id}` ? "处理中…" : model.configured ? "移除" : "配置"}
                </button>
              </div>
            ) : (
              <div className="row">
                <div className="row-hint">模型清单为空。</div>
              </div>
            )}
            <div className="row">
              <div className="row-hint" style={{ maxWidth: "none" }}>
                免费档只有 deepseek-v4.1-flash 这一个模型（官网公开目录）；上下文上限取控制台
                limits.context_tokens，缺失时按官网 200K 兜底。实测支持工具调用与图片输入；官网未声明
                输出上限与思考档位（模型内部有推理但无档位参数），条目按上述能力写入。写入的条目带
                wbCheckinOwner=megaseek 标记，移除 / 清 Key / 删账号时会自动摘掉，不影响你自己加的模型。
              </div>
            </div>
          </div>

          <div className="ferry-note">
            数据来自 megaseek.dev 控制台同源接口（/api/customer/me、/usage、/keys）；登录 cookie（仅
            ms_session）与 API Key 都存在 ~/.wb-checkin/megaseek-accounts.json（0600，仅本人可读）。
            MegaSeek 为独立第三方服务（与 DeepSeek 无关），免费额度与可用性以官网为准，建议只用于可丢弃的测试任务。
          </div>
        </>
      )}
    </>
  );
}
