import { useCallback, useEffect, useRef, useState } from "react";
import * as api from "../api";
import type { MaasAccount, MaasModel, MaasPackage, MaasState } from "../types";

/**
 * 蚂蚁数科 MaaS（Token Plan for Agent）面板。
 *
 * - 多账号登录（应用内 WebView 完成蚂蚁云 SSO），看额度 / 套餐包 / 邀请；
 * - 保存用户从官网复制来的 API Key（与登录 cookie 同存 0600 账号文件，只显示掩码）；
 * - 展示各模型的参考积分消耗倍率，点模型「配置 / 移除」或「一键配置」写进
 *   WorkBuddy 的 models.json（直连 https://maas-api.antdigital.com/v1，不做反代）。
 */

const LOGIN_POLL_MS = 1500;
const AUTO_REFRESH_MS = 60000;
const API_KEY_PAGE = "https://maas.antdigital.com/console/apiKey";
const PRICING_PAGE = "https://maas.antdigital.com/pricing";

function multiplierClass(value: number | null): string {
  if (value == null) return "";
  if (value <= 1) return "ok";
  if (value <= 3) return "";
  return "warn";
}

function formatCredit(value: number | null | undefined): string {
  if (typeof value !== "number" || !Number.isFinite(value)) return "—";
  return value.toLocaleString("zh-CN", { maximumFractionDigits: 2 });
}

function formatTime(ms: number): string {
  if (!ms) return "—";
  const date = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${date.getMonth() + 1}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

function formatDay(text: string): string {
  if (!text) return "";
  const match = /^(\d{4})-(\d{1,2})-(\d{1,2})/.exec(text.trim());
  if (!match) return text;
  return `${match[1]}-${match[2].padStart(2, "0")}-${match[3].padStart(2, "0")}`;
}

function statusLabel(status: string): string {
  switch (status.toUpperCase()) {
    case "ACTIVE":
      return "生效中";
    case "PENDING":
      return "待生效";
    case "EXHAUSTED":
      return "已用尽";
    case "EXPIRED":
      return "已过期";
    case "STOPPED":
      return "已停用";
    default:
      return status || "未知";
  }
}

function statusClass(status: string): string {
  const upper = status.toUpperCase();
  if (upper === "ACTIVE") return "pill ok";
  if (upper === "PENDING") return "pill warn";
  return "pill danger";
}

function accountTitle(account: MaasAccount): string {
  return account.name || account.loginName || account.email || account.id;
}

function accountMeta(account: MaasAccount): string {
  const title = accountTitle(account);
  return [
    account.loginName && account.loginName !== title ? account.loginName : "",
    account.email && account.email !== title ? account.email : "",
  ]
    .filter(Boolean)
    .join(" · ");
}

function Stat({ label, value }: { label: string; value: string }) {
  return (
    <div style={{ flex: 1, minWidth: 0, textAlign: "center" }}>
      <div style={{ fontSize: 18, fontWeight: 600, fontVariantNumeric: "tabular-nums" }}>{value}</div>
      <div className="row-hint" style={{ maxWidth: "none" }}>{label}</div>
    </div>
  );
}

export default function MaasPanel({
  active,
  onError,
}: {
  active: boolean;
  onError: (text: string) => void;
}) {
  const [state, setState] = useState<MaasState | null>(null);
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
        const next = await api.maasRefresh(accountId ?? stateRef.current?.activeId ?? undefined);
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
        const next = await api.maasState();
        if (cancelled) return;
        setState(next);
        if (next.activeId) {
          try {
            const refreshed = await api.maasRefresh(next.activeId);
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

  // 页面停留期间定时静默刷新当前账号额度。
  useEffect(() => {
    if (!active) return;
    const timer = window.setInterval(() => {
      const id = stateRef.current?.activeId;
      if (!id) return;
      void api
        .maasRefresh(id)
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
        void api.maasLoginCancel().catch(() => undefined);
      }
    },
    [],
  );

  // 登录轮询：主进程检测到 userInfo 可读后会保存账号并返回最新 state。
  useEffect(() => {
    if (!login) return;
    let cancelled = false;
    let inflight = false;
    const tick = async () => {
      if (inflight) return;
      inflight = true;
      try {
        const result = await api.maasLoginPoll();
        if (cancelled) return;
        if (!result.done) return;
        loginActiveRef.current = false;
        setLogin(false);
        if (result.status === "ok") {
          if (result.state) setState(result.state);
          setNotice("登录成功，账号已加入列表。");
          // 账号已保存，额度与模型清单随后静默刷新，不阻塞账号先出现在列表里。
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
      await api.maasLoginStart();
      loginActiveRef.current = true;
      setLogin(true);
      setNotice("登录窗口已打开，请在窗口里完成蚂蚁云账号登录。");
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
      await api.maasLoginCancel();
    } catch {
      /* 窗口可能已被用户关掉 */
    }
    setNotice("已取消登录。");
  }

  async function switchTo(accountId: string) {
    setBusy(`switch:${accountId}`);
    setNotice(null);
    try {
      const next = await api.maasSwitch(accountId);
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
      const next = await api.maasRemove(accountId);
      setState(next);
      setNotice("已删除这个账号在本机保存的登录态。");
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
      const result = await api.maasSetApiKey(accountId, value);
      setState(result.state);
      if (result.ok) {
        setKeyDraft("");
        setShowKey(false);
      }
      if (result.ok) setNotice(result.message);
      else onError(result.message);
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
      const result = await api.maasSetApiKey(accountId, "");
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
      const result = await api.maasConfigModel(modelId, enabled);
      setState(result.state);
      if (result.ok) setNotice(result.message);
      else onError(result.message);
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function configureAll() {
    setBusy("all");
    setNotice(null);
    try {
      const result = await api.maasConfigAll();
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
  const overview = snapshot?.overview ?? null;
  const packages: MaasPackage[] = snapshot?.packages ?? [];
  const referral = snapshot?.referral ?? null;
  const models: MaasModel[] = state?.models ?? [];
  const configuredCount = models.filter((item) => item.configured).length;
  const activeHasKey = Boolean(activeAccount?.hasApiKey);

  const remaining = overview?.totalRemainingCredit ?? null;
  const total = overview?.totalCredit ?? null;
  const remainingPct =
    total !== null && total > 0 && remaining !== null
      ? Math.max(0, Math.min(100, (remaining / total) * 100))
      : null;

  return (
    <>
      <div className="ferry-head">
        <div>
          <div className="ferry-title">蚂蚁数科 MaaS</div>
          <div className="ferry-sub">
            Token Plan for Agent 面板：登录蚂蚁云账号看额度 / 套餐 / 邀请；粘贴官网复制的 API Key
            （只存本机），再把模型一键配置到 WorkBuddy。直连 maas-api.antdigital.com，不做反代。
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
                已打开应用内登录窗口。在窗口里完成蚂蚁云账号登录（手机验证码或扫码均可），
                登录成功后窗口会自动关闭并把这个账号加入列表。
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
          <div className="big">还没有登录蚂蚁数科 MaaS</div>
          <div className="hint">
            点「登录账号」会弹出应用内登录窗口，登录完成后这里显示 Token Plan 的额度剩余、
            套餐包、邀请码 / 邀请链接；还可以保存 API Key 并把模型配置到 WorkBuddy。
            新用户可在官网免费领取 1,000 Credit（新客限 1 次）。
          </div>
          <div style={{ marginTop: 16 }}>
            <button
              className="btn primary"
              disabled={busy === "login" || login}
              onClick={() => void startLogin()}
            >
              {busy === "login" ? "打开中…" : "登录蚂蚁数科账号"}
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
              const title = accountTitle(account);
              const meta = accountMeta(account);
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
                      {title}
                    </div>
                    <div className="row-hint">
                      {meta ? `${meta} · ` : ""}
                      {statusHint}
                    </div>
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
                    title="只删除本机保存的 cookie，不影响蚂蚁数科网站上的账号"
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
                不影响蚂蚁数科网站上的账号。WorkBuddy 里已配置的 MaaS 条目会跟着当前账号的 Key 走。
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
                    <div className="row-label">Token Plan for Agent API Key</div>
                    <div className="row-hint">
                      到控制台「API Key」页复制 <b>Token Plan for Agent</b> 类型的 Key，粘贴到这里保存。
                      Key 和登录 cookie 存在同一个本机文件（~/.wb-checkin/maas-accounts.json，权限 0600），
                      页面只显示掩码；配置模型时会写进 WorkBuddy 的模型条目。
                    </div>
                  </div>
                  <div className="field">
                    <input
                      className="fh-mono"
                      type={showKey ? "text" : "password"}
                      autoComplete="off"
                      spellCheck={false}
                      placeholder={
                        activeAccount.hasApiKey
                          ? `已保存：${activeAccount.apiKeyMask}（粘贴新 Key 可替换）`
                          : "粘贴 sk-… API Key"
                      }
                      value={keyDraft}
                      onChange={(event) => setKeyDraft(event.target.value)}
                    />
                  </div>
                  <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
                    <div className="row-hint" style={{ flex: 1, minWidth: 160 }}>
                      {activeAccount.hasApiKey
                        ? `已保存 ${activeAccount.apiKeyMask}`
                        : "还没有保存 API Key；保存后才能把模型配置到 WorkBuddy。"}
                    </div>
                    <button className="btn sm ghost" onClick={() => setShowKey((value) => !value)}>
                      {showKey ? "隐藏" : "显示"}
                    </button>
                    {activeAccount.hasApiKey && (
                      <button
                        className="btn sm ghost"
                        disabled={busy === "key:clear"}
                        title="清除本机保存的 API Key；WorkBuddy 里的 MaaS 模型条目会一并移除"
                        onClick={() => void clearKey(activeAccount.id)}
                      >
                        {busy === "key:clear" ? "清除中…" : "清除"}
                      </button>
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
                      控制台 API Key 页：{API_KEY_PAGE}
                    </div>
                    <button
                      className="btn sm ghost"
                      onClick={() => void copyText(API_KEY_PAGE, "控制台 API Key 页地址")}
                    >
                      复制地址
                    </button>
                  </div>
                </div>
              </div>
            </>
          )}

          <div className="section-head">
            <h2>额度与剩余</h2>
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

            {overview ? (
              <>
                <div className="row">
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div className="row-label">剩余 Credit</div>
                    <div className="row-hint">
                      {formatCredit(remaining)} / {formatCredit(total)}
                      {remainingPct !== null ? ` · 剩余 ${remainingPct.toFixed(1)}%` : ""}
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
                          width: `${remainingPct ?? 0}%`,
                          background: "var(--accent)",
                        }}
                      />
                    </div>
                  </div>
                  <div style={{ textAlign: "right", flex: "none" }}>
                    <div style={{ fontSize: 26, fontWeight: 700, fontVariantNumeric: "tabular-nums" }}>
                      {formatCredit(remaining)}
                    </div>
                    <div className="row-hint">剩余 / 总量 {formatCredit(total)}</div>
                  </div>
                </div>
                <div className="row" style={{ alignItems: "stretch" }}>
                  <Stat label="本月已消耗" value={formatCredit(overview.monthlyConsumedCredit)} />
                  <Stat label="累计已消耗" value={formatCredit(overview.totalConsumedCredit)} />
                  <Stat
                    label="生效中套餐"
                    value={`${overview.activePackages?.length ?? 0} 个`}
                  />
                </div>
                {(overview.nearestExpirePackageName || overview.nearestExpireDays != null) && (
                  <div className="row">
                    <div>
                      <div className="row-label">最近到期</div>
                      <div className="row-hint">
                        {overview.nearestExpirePackageName || "—"}
                        {overview.nearestExpireDays != null
                          ? ` · 剩 ${Math.max(0, Math.round(overview.nearestExpireDays))} 天`
                          : ""}
                      </div>
                    </div>
                  </div>
                )}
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
                      : "点右上角「刷新」拉取当前账号的额度。"}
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

            {snapshot?.warnings?.length ? (
              <div className="row">
                <div className="row-hint" style={{ maxWidth: "none" }}>
                  {snapshot.warnings.join("；")}
                </div>
              </div>
            ) : null}
          </div>

          {packages.length > 0 && (
            <>
              <div className="section-head">
                <h2>套餐包</h2>
                <span className="sub">{packages.length} 个</span>
              </div>
              <div className="panel settings">
                {packages.map((pkg, index) => {
                  const name = pkg.packageDisplayName || pkg.packageName || "未命名套餐";
                  const period =
                    pkg.effectiveTime || pkg.expireTime
                      ? `${formatDay(pkg.effectiveTime) || "—"} ~ ${formatDay(pkg.expireTime) || "—"}`
                      : "";
                  const ratio =
                    typeof pkg.totalCredit === "number" && pkg.totalCredit > 0 && pkg.remainingCredit != null
                      ? Math.max(0, Math.min(100, (pkg.remainingCredit / pkg.totalCredit) * 100))
                      : null;
                  return (
                    <div className="row" key={pkg.instanceUniqueId || `${pkg.packageName}-${index}`}>
                      <div style={{ flex: 1, minWidth: 0 }}>
                        <div
                          className="row-label"
                          style={{ display: "flex", alignItems: "center", gap: 6, flexWrap: "wrap" }}
                        >
                          <span>{name}</span>
                          {pkg.status && (
                            <span className={statusClass(pkg.status)}>{statusLabel(pkg.status)}</span>
                          )}
                          {pkg.isCurrentDeducting && <span className="pill on">当前扣减</span>}
                        </div>
                        <div className="row-hint">
                          剩余 {formatCredit(pkg.remainingCredit)} / {formatCredit(pkg.totalCredit)}
                          {pkg.usedCredit != null ? `（已用 ${formatCredit(pkg.usedCredit)}）` : ""}
                          {period ? ` · ${period}` : ""}
                          {pkg.expireDays != null
                            ? ` · 剩 ${Math.max(0, Math.round(pkg.expireDays))} 天`
                            : ""}
                        </div>
                        {ratio !== null && (
                          <div
                            style={{
                              height: 4,
                              borderRadius: 2,
                              marginTop: 6,
                              background: "rgba(127,127,127,.22)",
                              overflow: "hidden",
                            }}
                          >
                            <div
                              style={{
                                height: "100%",
                                width: `${ratio}%`,
                                background: "var(--accent)",
                              }}
                            />
                          </div>
                        )}
                      </div>
                    </div>
                  );
                })}
              </div>
            </>
          )}

          <div className="section-head">
            <h2>模型</h2>
            <span className="sub">
              {models.length > 0
                ? configuredCount > 0
                  ? `已配置 ${configuredCount} / ${models.length} 个到 WorkBuddy`
                  : `${models.length} 个 · 尚未配置到 WorkBuddy`
                : "模型清单为空"}
            </span>
          </div>
          <div className="panel settings">
            <div className="row">
              <div style={{ flex: 1, minWidth: 0 }}>
                <div className="row-label">一键配置到 WorkBuddy</div>
                <div className="row-hint">
                  把清单里的 {models.length} 个 Token Plan for Agent 可用对话模型都用当前账号保存的 API Key
                  写进 WorkBuddy 的模型列表（模型 id 即模型名，端点 maas-api.antdigital.com/v1；
                  与已有自定义模型同名的会跳过）。重启 WorkBuddy 后可见。
                </div>
              </div>
              <button
                className="btn primary"
                disabled={!activeHasKey || busy === "all" || models.length === 0}
                onClick={() => void configureAll()}
              >
                {busy === "all" ? "配置中…" : "一键配置"}
              </button>
            </div>
            {!activeHasKey && (
              <div className="row">
                <div className="row-hint">
                  当前账号还没有保存 API Key：先在「API Key」区粘贴保存，才能配置模型。
                </div>
              </div>
            )}
            {models.map((model) => {
              const isBusy = busy === `model:${model.id}`;
              return (
                <div className="row" key={model.id}>
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div
                      className="row-label"
                      style={{ display: "flex", alignItems: "center", gap: 6, flexWrap: "wrap" }}
                    >
                      <span style={{ fontFamily: "ui-monospace, SFMono-Regular, Menlo, monospace" }}>
                        {model.id}
                      </span>
                      {model.vendor && <span className="pill">{model.vendor}</span>}
                      {model.multiplierText ? (
                        <span className={`pill ${multiplierClass(model.multiplier)}`}>
                          {model.multiplierText}
                        </span>
                      ) : (
                        <span className="pill">倍率未公布</span>
                      )}
                      {model.configured && <span className="pill ok">已配置</span>}
                    </div>
                    <div className="row-hint">
                      {model.scene ? `${model.scene} · ` : ""}
                      {model.multiplier != null
                        ? `参考积分消耗 ${model.multiplierText}（基准 qwen3.7-plus = 1x）`
                        : "官方文档未给出固定积分倍率，实际扣减以账单为准"}
                      {model.source === "docs" ? " · 来自文档快照" : ""}
                    </div>
                  </div>
                  <button
                    className={`btn sm${model.configured ? " ghost" : ""}`}
                    disabled={isBusy || (!model.configured && !activeHasKey)}
                    onClick={() => void configureModel(model.id, !model.configured)}
                  >
                    {isBusy ? "处理中…" : model.configured ? "移除" : "配置"}
                  </button>
                </div>
              );
            })}
            <div className="row">
              <div className="row-hint" style={{ maxWidth: "none" }}>
                清单来自控制台模型市场：只列 buyTypes 含 Token Plan for Agent（BY_CREDIT）且输出为文本的模型；
                读不到时退回内置的文档快照。倍率来自官网文档《Token Plan for Agent》的「文本与代码模型消耗倍率」（以 qwen3.7-plus = 1x 为基准，
                2026-12 快照）；它只用于估算同类任务的相对消耗，实际扣减以账单记录为准。
              </div>
            </div>
          </div>

          <div className="section-head">
            <h2>免费积分与套餐</h2>
            <span className="sub">官网公开信息（2026-12 快照，以官网为准）</span>
          </div>
          <div className="panel settings">
            <div className="row">
              <div style={{ flex: 1, minWidth: 0 }}>
                <div className="row-label">新用户免费领取 1,000 Credit</div>
                <div className="row-hint">
                  新客限 1 次，官网标注约 2,000 次对话；在定价页点「免费领取」即可（{PRICING_PAGE}）。
                </div>
              </div>
              <button
                className="btn sm ghost"
                onClick={() => void copyText(PRICING_PAGE, "定价页地址")}
              >
                复制定价页
              </button>
            </div>
            <div className="row">
              <div style={{ flex: 1, minWidth: 0 }}>
                <div className="row-label">邀请好友：双方各得 2,000 Credits</div>
                <div className="row-hint">
                  好友通过你的邀请链接注册并绑定，你和好友各得 2,000 Credits，活动规则以官网为准。
                </div>
              </div>
            </div>
            <div className="row">
              <div style={{ flex: 1, minWidth: 0 }}>
                <div className="row-label">付费套餐（月付）</div>
                <div className="row-hint">
                  探索版 ¥29 / 3,750 · 构建版 ¥189 / 27,500 · 进阶版 ¥689 / 100,000 · 规模版
                  ¥1,289 / 200,000（单位：Credit / 月）
                </div>
              </div>
            </div>
          </div>

          <div className="section-head">
            <h2>邀请</h2>
            {referral?.inviteUrl ? (
              <span className="sub">好友注册并绑定后双方都有 Credit 奖励</span>
            ) : null}
          </div>
          <div className="panel settings">
            {!referral ? (
              <div className="row">
                <div className="row-hint">
                  {activeAccount?.status === "unauthorized"
                    ? activeHasKey
                      ? "登录信息已过期；API Key 仍可使用，重新登录后可查看邀请信息。"
                      : "登录态失效，重新登录后可见邀请信息。"
                    : "还没有邀请信息，点右上角「刷新」拉取。"}
                </div>
              </div>
            ) : !referral.eligible && !referral.referralCode && !referral.inviteUrl ? (
              <div className="row">
                <div className="row-hint">当前账号暂无邀请资格（接口返回 eligible=false）。</div>
              </div>
            ) : (
              <>
                <div className="row">
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div className="row-label">邀请码</div>
                    <div
                      className="row-hint"
                      style={{
                        fontFamily: "ui-monospace, SFMono-Regular, Menlo, monospace",
                        fontSize: 14,
                        color: "var(--text)",
                        userSelect: "all",
                      }}
                    >
                      {referral.referralCode || "—"}
                    </div>
                  </div>
                  <button
                    className="btn sm"
                    disabled={!referral.referralCode}
                    onClick={() => void copyText(referral.referralCode, "邀请码")}
                  >
                    复制邀请码
                  </button>
                </div>
                <div className="row">
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div className="row-label">邀请链接</div>
                    <div
                      className="row-hint"
                      style={{ wordBreak: "break-all", userSelect: "all", maxWidth: "none" }}
                    >
                      {referral.inviteUrl || "—"}
                    </div>
                  </div>
                  <button
                    className="btn sm"
                    disabled={!referral.inviteUrl}
                    onClick={() => void copyText(referral.inviteUrl, "邀请链接")}
                  >
                    复制链接
                  </button>
                </div>
                <div className="row" style={{ alignItems: "stretch" }}>
                  <Stat
                    label="已邀请好友"
                    value={referral.invitedCount != null ? `${formatCredit(referral.invitedCount)} 人` : "—"}
                  />
                  <Stat
                    label="累计获得 Credit"
                    value={
                      referral.earnedCredit != null ? formatCredit(referral.earnedCredit) : "—"
                    }
                  />
                </div>
                {referral.recentRecords.length > 0 && (
                  <div className="row" style={{ display: "block" }}>
                    <div className="row-label" style={{ marginBottom: 6 }}>
                      最近邀请记录
                    </div>
                    {referral.recentRecords.slice(0, 8).map((record, index) => (
                      <div
                        key={index}
                        className="row-hint"
                        style={{ maxWidth: "none", padding: "2px 0" }}
                      >
                        {record.friendIdMasked || "好友"} · {record.bindChannel || "—"} ·{" "}
                        {record.bindTime || "—"}
                        {typeof record.rewardedCredit === "number"
                          ? ` · +${formatCredit(record.rewardedCredit)} Credit`
                          : ""}
                      </div>
                    ))}
                  </div>
                )}
              </>
            )}
          </div>

          <div className="ferry-note">
            数据来自 maas.antdigital.com 控制台同源接口；登录 cookie 与 API Key 都存在
            ~/.wb-checkin/maas-accounts.json（0600，仅本人可读）。配置模型只写带
            wbCheckinOwner=maas 标记的条目到 ~/.workbuddy/models.json，不影响你自己加的模型。
          </div>
        </>
      )}
    </>
  );
}
