import { useCallback, useEffect, useState } from "react";
import * as api from "../api";
import type { InjectEntry, LoomyAccount, LoomyState } from "../types";
import ModelInjectPicker, { type ModelRow } from "./ModelInjectPicker";
import { ErrorList } from "./ErrorList";

/**
 * Loomy（讯飞桌面 AI 助理）：把账号积分对应的模型额度接进 WorkBuddy。
 *
 * 登录是「网页登录」：点按钮 → 网关在浏览器里打开本机登录页 → 手机号 + 短信验证码。
 * 不用官方网页的 cookie，因为桌面模型网关只认账号服务发的 session（14 天）。
 *
 * 多个账号同时保存，同一时间只启用一个；启用哪个，WorkBuddy 里就出现哪个账号的模型。
 */

const POLL_MS = 8000;
const QUOTA_POLL_MS = 120000;
const LOGIN_POLL_MS = 2000;
const LOGIN_TIMEOUT_MS = 10 * 60 * 1000;
const FALLBACK: InjectEntry = { enabled: false, rotate: [], inject: ["auto"] };

function fmt(n: number | null | undefined) {
  if (typeof n !== "number" || !Number.isFinite(n)) return "—";
  return n.toLocaleString("zh-CN");
}

function daysText(account: LoomyAccount) {
  if (account.dead) return "登录态已过期";
  if (account.daysLeft === null || account.daysLeft === undefined) return "登录态有效期未知";
  return `登录态剩余 ${account.daysLeft} 天`;
}

export default function LoomyPanel({
  active,
  onError,
}: {
  active: boolean;
  onError: (text: string) => void;
}) {
  const [state, setState] = useState<LoomyState | null>(null);
  const [inject, setInject] = useState<InjectEntry>(FALLBACK);
  const [busy, setBusy] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [quotaError, setQuotaError] = useState("");
  const [testResult, setTestResult] = useState<string | null>(null);
  const [checkinNotice, setCheckinNotice] = useState<string | null>(null);
  const [waiting, setWaiting] = useState(false);
  const [loginUrl, setLoginUrl] = useState("");
  const [confirmRemove, setConfirmRemove] = useState<string | null>(null);

  const offline = state?.offline === true;
  const credential = state?.credential === true;
  const expired = state?.expired === true;
  const accounts = state?.accounts || [];
  const catalog = state?.catalog || [];

  const refresh = useCallback(async () => {
    try {
      const next = await api.loomyState();
      setState(next);
      if (!next.offline && next.inject && typeof next.inject === "object") {
        setInject({
          enabled: next.inject.enabled === true,
          rotate: Array.isArray(next.inject.rotate) ? next.inject.rotate : [],
          inject: next.inject.inject?.length ? next.inject.inject : ["auto"],
        });
      }
    } catch (error) {
      onError(String(error));
    }
  }, [onError]);

  const refreshQuota = useCallback(async (force = false, silent = false) => {
    if (!silent) setBusy((b) => b ?? "quota");
    try {
      await api.loomyQuota(force);
      setQuotaError("");
      await refresh();
    } catch (error) {
      // 静默轮询失败不要弹窗刷屏，留在面板里说明原因
      if (silent) setQuotaError(String(error));
      else onError(String(error));
    } finally {
      if (!silent) setBusy(null);
    }
  }, [onError, refresh]);

  useEffect(() => {
    if (!active) return;
    void refresh();
    const timer = window.setInterval(() => void refresh(), POLL_MS);
    return () => window.clearInterval(timer);
  }, [active, refresh]);

  useEffect(() => {
    if (!active || !credential) return;
    void refreshQuota(false, true);
    const timer = window.setInterval(() => void refreshQuota(false, true), QUOTA_POLL_MS);
    return () => window.clearInterval(timer);
  }, [active, credential, refreshQuota]);

  // 登录页在浏览器里，面板只能靠状态轮询知道「登完了没有」
  useEffect(() => {
    if (!waiting) return;
    const startedAt = Date.now();
    const timer = window.setInterval(() => {
      void (async () => {
        if (Date.now() - startedAt > LOGIN_TIMEOUT_MS) {
          setWaiting(false);
          setNotice("登录页已超时，需要的话重新点一次「网页登录」。");
          return;
        }
        try {
          const status = await api.loomyLoginStatus();
          if (status.state !== "success") return;
          setWaiting(false);
          setLoginUrl("");
          await refresh();
          setNotice(`登录成功：${status.phone || "账号已加入"}，可以在下面切换启用。`);
        } catch {
          // 网关忙/刚重启时偶发失败，下一轮再试
        }
      })();
    }, LOGIN_POLL_MS);
    return () => window.clearInterval(timer);
  }, [waiting, refresh]);

  useEffect(() => {
    if (!confirmRemove) return;
    const timer = window.setTimeout(() => setConfirmRemove(null), 4000);
    return () => window.clearTimeout(timer);
  }, [confirmRemove]);

  async function doLogin() {
    setBusy("login");
    setNotice(null);
    setQuotaError("");
    try {
      const started = await api.loomyLogin();
      setLoginUrl(started.url);
      setWaiting(true);
      setNotice(
        started.opened
          ? "浏览器已打开登录页。填手机号收验证码，登录完成后这里会自动刷新。"
          : `没能自动唤起浏览器，请手动打开这个地址：${started.url}`,
      );
    } catch (error) {
      setWaiting(false);
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function doActivate(account: LoomyAccount) {
    if (account.active || busy) return;
    setBusy(`activate:${account.id}`);
    setNotice(null);
    try {
      await api.loomySetActive(account.id);
      await refresh();
      setNotice(`已切换到 ${account.phone}，WorkBuddy 里只保留这个账号的模型。`);
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function doRemove(account: LoomyAccount) {
    if (confirmRemove !== account.id) {
      setConfirmRemove(account.id);
      return;
    }
    setConfirmRemove(null);
    setBusy(`remove:${account.id}`);
    setNotice(null);
    try {
      await api.loomyRemoveAccount(account.id);
      await refresh();
      setNotice(`已移除 ${account.phone}。`);
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function doSave(next: InjectEntry) {
    setBusy("save");
    setNotice(null);
    try {
      await api.freehubSetInject("loomy", next);
      await api.loomySave(next.rotate);
      const msg = await api.freehubInjectModels();
      setInject(next);
      setNotice(msg);
      await refresh();
    } catch (error) {
      onError(String(error));
      throw error;
    } finally {
      setBusy(null);
    }
  }

  // 平台开关：只管「这个平台的模型要不要写进 WorkBuddy」，账号、登录态、模型勾选都原样保留，
  // 重新打开不用再配一遍。关掉时网关会连已写入的条目一起摘掉（inject.loomy.enabled=false）。
  // 单独一个 handler 是为了不碰 rotate —— 顶部只切开关，不该顺手改模型的勾选。
  async function doTogglePlatform(next: boolean) {
    setBusy("platform");
    setNotice(null);
    try {
      const value = { ...inject, enabled: next };
      await api.freehubSetInject("loomy", value);
      const message = await api.freehubInjectModels();
      setInject(value);
      setNotice(message);
      await refresh();
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function doTest() {
    setBusy("test");
    setTestResult(null);
    try {
      const r = await api.loomyTest(inject.rotate[0]);
      const text = (r as unknown as { content?: string })?.content || r.text || "";
      setTestResult(`测试成功：${String(text).slice(0, 160)}`);
      void refreshQuota(true, true);
    } catch (error) {
      setTestResult(`测试失败：${String(error)}`);
    } finally {
      setBusy(null);
    }
  }

  // 签到：成功就地更新，不整页刷新（整页会让上面的输入框闪一下）
  async function doCheckin() {
    setBusy("checkin");
    setCheckinNotice(null);
    try {
      const r = await api.loomyCheckin();
      if (r.needVerify && r.verifyUrl) {
        // 风控要人机验证：在浏览器里开验证页，页面自己把结果回传给网关
        window.open(r.verifyUrl, "_blank", "noopener,noreferrer");
        setCheckinNotice("需要在浏览器里完成一次人机验证，验证后会自动领取积分。");
        return;
      }
      if (r.ok) {
        setCheckinNotice(r.message || "签到成功");
        void refreshQuota(true, true);
      } else {
        setCheckinNotice(r.error || r.message || "签到失败");
      }
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function doToggleAutoCheckin(next: boolean) {
    setBusy("auto");
    try {
      await api.loomySetAutoCheckin(next);
      setState((prev) => (prev && prev.checkin ? { ...prev, checkin: { ...prev.checkin, autoCheckin: next } } : prev));
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  const labels = state?.labels || {};
  const rows: ModelRow[] = catalog.map((m) => ({
    id: m.id,
    label: labels[m.id] || m.name || m.id,
    hint: m.multiplier ? `${m.id} · 积分倍率 x${m.multiplier}` : m.id,
  }));

  const quota = state?.quota || null;
  const checkin = state?.checkin || null;

  return (
    <>
      <div className="ferry-head">
        <div>
          <div className="ferry-title">Loomy（讯飞）</div>
          <div className="ferry-sub">
            用讯飞 Loomy 账号的积分额度反代它的模型网关（OpenAI 兼容，网关只补鉴权头直接转发）。
            可以存多个账号，同一时间只启用一个；模型手动勾选后写入 WorkBuddy。
          </div>
        </div>
        <div className="ferry-actions">
          <button className="btn" disabled={busy === "quota" || !credential} onClick={() => void refreshQuota(true)}>
            {busy === "quota" ? "查询中…" : "刷新积分"}
          </button>
          {/* 空态下面那块卡片已经有「网页登录」了，这里不再重复给第二个入口 */}
          {accounts.length > 0 && (
            <button className="btn primary" disabled={busy === "login" || offline} onClick={() => void doLogin()}>
              {busy === "login" ? "打开中…" : "添加账号"}
            </button>
          )}
        </div>
      </div>

      {/* 平台开关放在登录区上面：没登录时也要看得见，否则用户没法先决定「这个渠道我不用」 */}
      <div className="panel settings">
        <div className="row">
          <div>
            <div className="row-label">启用这个平台</div>
            <div className="row-hint">
              关掉后 Loomy 的模型不写进 WorkBuddy，已经写进去的也一起摘掉；
              账号、登录态和模型勾选都保留，重新打开不用再配一遍。
            </div>
          </div>
          <button
            className="switch"
            data-on={inject.enabled}
            disabled={busy === "platform" || offline}
            aria-label="切换 Loomy 启用状态"
            onClick={() => void doTogglePlatform(!inject.enabled)}
          />
        </div>
      </div>

      {notice && (
        <div className="ferry-note">
          {notice}
          {waiting && loginUrl && (
            <>
              {" "}
              <button
                type="button"
                onClick={() => void doLogin()}
                style={{ border: 0, background: "none", padding: 0, font: "inherit", color: "var(--accent)", cursor: "pointer" }}
              >
                没看到浏览器？再开一次
              </button>
            </>
          )}
        </div>
      )}
      {expired && state?.error && <div className="banner">{state.error}</div>}
      {!expired && quotaError && <div className="banner">积分查询失败：{quotaError}</div>}

      {offline ? (
        <div className="empty">
          <div className="big">网关未运行</div>
          <div className="hint">{state?.message || "到其他标签点「启动网关」再试"}</div>
        </div>
      ) : !accounts.length ? (
        <>
          <div className="section-head"><h2>登录</h2></div>
          <div className="panel settings">
            <div className="row">
              <div>
                <div className="row-label">还没有 Loomy 账号</div>
                <div className="row-hint">
                  点「网页登录」会打开浏览器里的登录页，用手机号收一条短信验证码就行，
                  不用记密码。登录态 14 天，到期再来一次。
                </div>
              </div>
              <button className="btn primary" disabled={busy === "login"} onClick={() => void doLogin()}>
                {busy === "login" ? "打开中…" : "网页登录"}
              </button>
            </div>
            <div className="row">
              <div className="row-hint">
                可以登录多个账号，但同一时间只启用一个 —— 启用哪个，WorkBuddy 的模型列表里就是哪个账号的额度。
              </div>
            </div>
          </div>
        </>
      ) : (
        <>
          <div className="section-head"><h2>账号</h2></div>
          <div className="panel settings">
            {accounts.map((account) => {
              const dead = account.dead;
              return (
                <div className="row" key={account.id}>
                  <button
                    className="acct-radio"
                    data-on={account.active}
                    aria-label={account.active ? "当前启用" : "启用这个账号"}
                    disabled={busy === `activate:${account.id}`}
                    onClick={() => void doActivate(account)}
                  />
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div className="row-label" style={{ display: "flex", alignItems: "center", gap: 8 }}>
                      <span>{account.phone || "未知号码"}</span>
                      {account.active && <span className="pill on">启用中</span>}
                      {dead && <span className="pill" style={{ color: "var(--danger)" }}>已过期</span>}
                    </div>
                    <div className="row-hint">
                      {daysText(account)}
                      {account.quota ? ` · 可用积分 ${fmt(account.quota.available)}` : ""}
                      {account.userid ? ` · userid ${account.userid}` : ""}
                    </div>
                  </div>
                  <div style={{ display: "flex", gap: 6, flex: "none" }}>
                    <button className="btn sm" disabled={busy === "login"} onClick={() => void doLogin()}>
                      {dead ? "重新登录" : "续登"}
                    </button>
                    <button
                      className={`btn sm ghost${confirmRemove === account.id ? " danger" : ""}`}
                      disabled={busy === `remove:${account.id}`}
                      onClick={() => void doRemove(account)}
                    >
                      {confirmRemove === account.id ? "确认移除" : "移除"}
                    </button>
                  </div>
                </div>
              );
            })}
            <div className="row">
              <div className="row-hint" style={{ flex: 1 }}>
                只有「启用中」的账号会写进 WorkBuddy。切换账号后重启 WorkBuddy 才会刷新模型列表。
              </div>
            </div>
          </div>

          {credential && (
            <>
              <div className="section-head"><h2>积分</h2></div>
              <div className="panel settings">
                <div className="row">
                  <div>
                    <div className="row-label">可用积分</div>
                    <div className="row-hint">
                      永久 {quota ? fmt(quota.balance) : "—"} · 每日赠送 {quota ? fmt(quota.dailyBalance) : "—"}
                      {"　"}（每日额度次日刷新、不累积，扣费优先用每日那部分）
                    </div>
                  </div>
                  <div style={{ textAlign: "right", flex: "none" }}>
                    <div style={{ fontSize: 26, fontWeight: 700, color: "var(--text)" }}>
                      {quota ? fmt(quota.available) : "—"}
                    </div>
                    <div className="row-hint">
                      {quota?.updatedAt
                        ? `更新于 ${new Date(quota.updatedAt * 1000).toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit" })}`
                        : "尚未查询"}
                    </div>
                  </div>
                </div>

                {/* 每日签到：和豆包一样，网关启动后自动试一次，跨日自动补签 */}
                <div className="row">
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div className="row-label">每日签到</div>
                    <div className="row-hint">
                      {checkin?.status === "claimed"
                        ? `今天已领取 ${fmt(checkin.amount)} 积分`
                        : checkin?.status === "inactive"
                          ? "当前账号不参与每日签到（团队 / 企业号）"
                          : checkin?.status === "available"
                            ? `今天可领 ${fmt(checkin.amount)} 积分，领取后次日刷新`
                            : "尚未查询今日签到态"}
                      {checkin?.resetsAt ? ` · ${new Date(checkin.resetsAt).toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit" })} 重置` : ""}
                    </div>
                    {checkinNotice && <div className="row-hint" style={{ marginTop: 4 }}>{checkinNotice}</div>}
                    {!checkinNotice && checkin?.lastResult === "blocked" && checkin.lastMessage && (
                      <div className="row-hint" style={{ marginTop: 4 }}>{checkin.lastMessage}</div>
                    )}
                  </div>
                  <div style={{ display: "flex", gap: 8, alignItems: "center", flex: "none" }}>
                    <label className="row-hint" style={{ display: "flex", alignItems: "center", gap: 6, cursor: "pointer" }}>
                      <input
                        type="checkbox"
                        checked={checkin?.autoCheckin !== false}
                        disabled={busy === "auto"}
                        onChange={(e) => void doToggleAutoCheckin(e.target.checked)}
                      />
                      自动签到
                    </label>
                    <button
                      className="btn sm"
                      disabled={busy === "checkin" || !credential || checkin?.status === "claimed"}
                      onClick={() => void doCheckin()}
                    >
                      {busy === "checkin" ? "签中…" : checkin?.status === "claimed" ? "今日已签" : "立即签到"}
                    </button>
                  </div>
                </div>
              </div>
            </>
          )}

          <div className="section-head"><h2>模型与 WorkBuddy 注入</h2></div>
          <div className="panel settings">
            {rows.length ? (
              <ModelInjectPicker
                provider="loomy"
                rows={rows}
                entry={inject}
                busy={busy === "save"}
                showEnable={false}
                autoHint="按「轮换」勾选的模型依次尝试；积分倍率越高的模型越不经用（Spark X2.5 是 x0.1）"
                onSave={doSave}
              />
            ) : (
              <div className="row">
                <div className="row-hint">
                  这个账号还没拉到模型清单。点右上角「刷新积分」或重新登录一次试试。
                </div>
              </div>
            )}
          </div>

          <div className="section-head"><h2>连通测试</h2></div>
          <div className="panel settings">
            <div className="row">
              <div>
                <div className="row-label">真发一次请求</div>
                <div className="row-hint">用轮换列表里第一个模型问一句「只回两个字：可用」，会消耗少量积分。</div>
              </div>
              <button className="btn" disabled={busy === "test" || !credential} onClick={() => void doTest()}>
                {busy === "test" ? "测试中…" : "测试"}
              </button>
            </div>
            {testResult && <div className="ferry-note">{testResult}</div>}
          </div>

          <div className="ferry-note">
            这是「反代」方案：走 Loomy 桌面客户端自己的登录协议和模型网关，不是讯飞公开 API，官方改协议就可能失效。
            登录态只存在本机网关的 config.json（权限 600），不会上传；登录页也由本机网关提供。
          </div>
        </>
      )}

      <ErrorList channel="loomy" active={active} />
    </>
  );
}
