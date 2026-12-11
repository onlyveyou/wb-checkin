import { useCallback, useEffect, useRef, useState } from "react";
import * as api from "../api";
import type { CroliLoginStart, CroliModelsResult, CroliState } from "../types";

/**
 * Croli：网页登录 + 多账号 + 积分签到 + 模型注入。
 *
 * 登录不经过 Croli 桌面客户端：点「网页登录」后主进程申请一轮 Clerk 授权
 * （PKCE + 本机回环回调），用系统默认浏览器打开 Croli 的登录页，登录完成
 * 后在浏览器里跳回本机端口，主进程拿 code 换 token 存下。
 *
 * 模型走它自己的 OpenAI 兼容网关（`ds.croli.net/v1`）：登录后主进程用账号
 * 换一把 `sk-` key，读回模型清单，登录成功时自动写进 WorkBuddy 的 models.json。
 */

const STATE_POLL_MS = 15000;
const LOGIN_POLL_MS = 1500;

function accountTitle(account: { email: string; name: string; id: string }) {
  return account.email || account.name || account.id;
}

export default function CroliPanel({
  active,
  onError,
}: {
  active: boolean;
  onError: (text: string) => void;
}) {
  const [state, setState] = useState<CroliState | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [checkinNotice, setCheckinNotice] = useState<string | null>(null);
  const [login, setLogin] = useState<(CroliLoginStart & { status: string }) | null>(null);
  const [probe, setProbe] = useState<string | null>(null);
  const [confirmRemove, setConfirmRemove] = useState<string | null>(null);
  const [models, setModels] = useState<CroliModelsResult | null>(null);
  const [injectNotice, setInjectNotice] = useState<string | null>(null);
  const [injecting, setInjecting] = useState(false);
  /** 每个账号只自动注入一次，避免后台轮询把 models.json 反复重写。 */
  const autoInjected = useRef<string>("");

  const loginRef = useRef(login);
  loginRef.current = login;

  const refresh = useCallback(async () => {
    try {
      const next = await api.croliState();
      setState(next);
    } catch (error) {
      onError(String(error));
    }
  }, [onError]);

  /** 读一次模型清单（不写文件），面板上显示「能用的模型 / 已注入」。 */
  const loadModels = useCallback(async () => {
    try {
      const next = await api.croliModels();
      setModels(next);
      return next;
    } catch (error) {
      onError(String(error));
      return null;
    }
  }, [onError]);

  const doInject = useCallback(
    async (silent = false) => {
      setInjecting(true);
      if (!silent) setInjectNotice(null);
      try {
        const result = await api.croliInject();
        if (result.ok) {
          setInjectNotice(result.message || `已写入 ${result.count} 个模型`);
        } else {
          setInjectNotice(`注入失败：${result.error || "未知原因"}`);
        }
        await loadModels();
      } catch (error) {
        if (!silent) onError(String(error));
      } finally {
        setInjecting(false);
      }
    },
    [loadModels, onError],
  );

  useEffect(() => {
    if (!active) return;
    void refresh();
    const handle = window.setInterval(() => void refresh(), STATE_POLL_MS);
    return () => window.clearInterval(handle);
  }, [active, refresh]);

  // 登录后自动注入：每个账号一次。换账号会重新走一遍（key 与模型清单是按账号的）。
  useEffect(() => {
    if (!active || !state?.loggedIn) return;
    const id = state.activeId;
    if (!id || autoInjected.current === id) return;
    autoInjected.current = id;
    void (async () => {
      const list = await loadModels();
      if (list?.ok) {
        await doInject(true);
      }
    })();
  }, [active, state?.loggedIn, state?.activeId, loadModels, doInject]);

  // 登录轮询：回调一到主进程就换 token，这里只负责看结果
  useEffect(() => {
    if (!login || login.status === "ok" || login.status === "error") return;
    let cancelled = false;
    const tick = async () => {
      try {
        const result = await api.croliLoginPoll(login.loginId);
        if (cancelled) return;
        if (result.done) {
          setLogin(null);
          if (result.status === "ok") {
            setNotice("登录成功，账号已加入列表。");
            await refresh();
          } else {
            setNotice(result.error || "登录失败");
          }
        } else if (result.status === "exchanging") {
          setLogin((prev) => (prev ? { ...prev, status: "exchanging" } : prev));
        }
      } catch (error) {
        if (!cancelled) onError(String(error));
      }
    };
    void tick();
    const handle = window.setInterval(() => void tick(), LOGIN_POLL_MS);
    return () => {
      cancelled = true;
      window.clearInterval(handle);
    };
  }, [login, onError, refresh]);

  async function startLogin() {
    setBusy("login");
    setNotice(null);
    setCheckinNotice(null);
    try {
      const started = await api.croliLoginStart();
      await api.croliLoginOpen(started.loginId);
      setLogin({ ...started, status: "pending" });
      setNotice("已在浏览器里打开登录页，登录完成后这里会自动更新。");
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function reopenLogin() {
    if (!login) return;
    try {
      await api.croliLoginOpen(login.loginId);
    } catch (error) {
      onError(String(error));
    }
  }

  async function cancelLogin() {
    if (!login) return;
    try {
      await api.croliLoginCancel(login.loginId);
    } catch {
      // 取消失败也不影响：会话自己会超时
    }
    setLogin(null);
    setNotice("已取消这次登录。");
  }

  async function switchTo(id: string) {
    setBusy(`switch:${id}`);
    setNotice(null);
    setCheckinNotice(null);
    try {
      await api.croliSwitch(id);
      await refresh();
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function removeAccount(id: string) {
    if (confirmRemove !== id) {
      setConfirmRemove(id);
      return;
    }
    setBusy(`remove:${id}`);
    setConfirmRemove(null);
    try {
      await api.croliRemove(id);
      setNotice("已删除这个账号的本地登录态。");
      await refresh();
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function doCheckin() {
    setBusy("checkin");
    setCheckinNotice(null);
    try {
      const result = await api.croliCheckin();
      if (result.ok) {
        const awarded = typeof result.awarded === "number" ? `，+${result.awarded}` : "";
        setCheckinNotice(`${result.message || "签到成功"}${awarded}`);
        await refresh();
      } else {
        setCheckinNotice(result.error || "签到失败");
      }
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  async function showProbe() {
    setBusy("probe");
    try {
      const raw = await api.croliProbe();
      setProbe(JSON.stringify(raw, null, 2));
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  }

  const accounts = state?.accounts || [];
  const activeAccount = accounts.find((item) => item.active) || null;
  const balance = state?.balance || null;
  const checkin = state?.checkin || null;
  const loggedIn = !!state?.loggedIn;

  return (
    <>
      <div className="ferry-head">
        <div>
          <div className="ferry-title">Croli</div>
          <div className="ferry-sub">
            用 Croli 账号的积分额度。网页登录走它自己的授权页（系统默认浏览器），不需要装 Croli 桌面版；
            可以存多个账号，同一时间只启用一个，登录后模型会自动注入 WorkBuddy。
          </div>
        </div>
        <div className="ferry-actions">
          <button className="btn" disabled={busy === "probe" || !loggedIn} onClick={() => void showProbe()}>
            {busy === "probe" ? "读取中…" : "诊断"}
          </button>
          {accounts.length > 0 && (
            <button className="btn primary" disabled={busy === "login" || !!login} onClick={() => void startLogin()}>
              {busy === "login" ? "打开中…" : "添加账号"}
            </button>
          )}
        </div>
      </div>

      {notice && <div className="ferry-note">{notice}</div>}
      {state?.error && <div className="banner">{state.error}</div>}

      {/* 登录进行中：把状态顶在最上面，别让人以为点了没反应 */}
      {login && (
        <div className="panel settings">
          <div className="row">
            <div style={{ flex: 1, minWidth: 0 }}>
              <div className="row-label">
                {login.status === "exchanging" ? "正在完成登录…" : "等待浏览器里完成登录"}
              </div>
              <div className="row-hint">
                登录页已经用系统默认浏览器打开。没有看到？点「重新打开登录页」。
                同一轮登录 {Math.max(1, Math.round(login.expiresIn / 60))} 分钟内有效。
              </div>
            </div>
            <button className="btn sm" onClick={() => void reopenLogin()}>重新打开登录页</button>
            <button className="btn sm ghost" onClick={() => void cancelLogin()}>取消</button>
          </div>
        </div>
      )}

      {!state ? (
        <div className="panel settings">
          <div className="row">
            <div className="row-hint">正在读取账号…</div>
          </div>
        </div>
      ) : !loggedIn ? (
        <div className="empty">
          <div className="big">还没有登录 Croli</div>
          <div className="hint">
            点下面的「网页登录」，浏览器会打开 Croli 的登录页；登录完成后这里会自动出现账号、积分、签到与模型。
          </div>
          <div style={{ marginTop: 16 }}>
            <button className="btn primary" disabled={busy === "login" || !!login} onClick={() => void startLogin()}>
              {busy === "login" ? "打开中…" : "网页登录"}
            </button>
          </div>
        </div>
      ) : (
        <>
          <div className="section-head"><h2>账号</h2></div>
          <div className="panel settings">
            {accounts.map((account) => {
              const isCurrent = account.active;
              const days = account.daysLeft;
              return (
                <div className="row" key={account.id}>
                  <button
                    className="acct-radio"
                    data-on={isCurrent}
                    aria-label={isCurrent ? "当前账号" : "切换到这个账号"}
                    onClick={() => !isCurrent && void switchTo(account.id)}
                  />
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div className="row-label" style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                      {accountTitle(account)}
                    </div>
                    <div className="row-hint">
                      {account.name && account.email ? `${account.name} · ` : ""}
                      {account.expired
                        ? "登录已过期，需要重新登录"
                        : days > 0
                          ? `登录态还有 ${days} 天`
                          : "登录态长期有效"}
                    </div>
                  </div>
                  {isCurrent && <span className="pill on">使用中</span>}
                  <button
                    className={`btn sm${confirmRemove === account.id ? " primary" : " ghost"}`}
                    disabled={busy === `remove:${account.id}`}
                    title="只删除本机保存的登录态，不影响 Croli 那边的账号"
                    onClick={() => void removeAccount(account.id)}
                  >
                    {busy === `remove:${account.id}` ? "删除中…" : confirmRemove === account.id ? "确认删除" : "删除"}
                  </button>
                </div>
              );
            })}
            <div className="row">
              <div className="row-hint" style={{ flex: 1 }}>
                切换只改本机用哪个账号；删掉一个账号不会影响 Croli 网站上的账号本身。
              </div>
              {confirmRemove && (
                <button className="btn sm ghost" onClick={() => setConfirmRemove(null)}>取消</button>
              )}
            </div>
          </div>

          <div className="section-head"><h2>积分</h2></div>
          <div className="panel settings">
            <div className="row">
              <div style={{ flex: 1 }}>
                <div className="row-label">
                  {balance?.ok && typeof balance.amount === "number"
                    ? `${balance.amount} 积分`
                    : balance?.ok
                      ? "已登录（上游未返回可用余额字段）"
                      : "余额读取失败"}
                </div>
                <div className="row-hint">
                  {balance?.ok
                    ? `账号 ${activeAccount ? accountTitle(activeAccount) : ""}`
                    : balance?.error || "点右上角「诊断」看上游原始回答"}
                </div>
              </div>
              <button className="btn sm" disabled={busy === "checkin"} onClick={() => void refresh()}>刷新</button>
            </div>
          </div>

          <div className="section-head"><h2>模型</h2></div>
          <div className="panel settings">
            <div className="row">
              <div style={{ flex: 1, minWidth: 0 }}>
                <div className="row-label">
                  {models?.ok
                    ? `${models.count} 个模型可用${models.injected > 0 ? ` · 已注入 ${models.injected} 个` : " · 尚未注入"}`
                    : models
                      ? "模型清单读取失败"
                      : "正在读取模型清单…"}
                </div>
                <div className="row-hint">
                  {models?.ok
                    ? "注入后这些模型会出现在 WorkBuddy 的模型列表里，直接用这个账号的额度，不需要打开 Croli 客户端。"
                    : models?.error || "登录后会自动读一次上游的模型清单。"}
                </div>
              </div>
              <button
                className="btn sm"
                disabled={injecting || busy === "models"}
                onClick={() => {
                  setBusy("models");
                  void loadModels().finally(() => setBusy(null));
                }}
              >
                {busy === "models" ? "读取中…" : "刷新"}
              </button>
              <button className="btn primary" disabled={injecting || !models?.ok} onClick={() => void doInject()}>
                {injecting ? "注入中…" : "注入模型"}
              </button>
            </div>
            {injectNotice && <div className="ferry-note">{injectNotice}</div>}
          </div>

          <div className="section-head"><h2>每日签到</h2></div>
          <div className="panel settings">
            <div className="row">
              <div style={{ flex: 1, minWidth: 0 }}>
                <div className="row-label">
                  {checkin?.ok
                    ? checkin.taskId
                      ? checkin.label || "每日签到"
                      : "任务清单里没有签到任务"
                    : "读取签到任务失败"}
                </div>
                <div className="row-hint">
                  {checkin?.ok
                    ? checkin.taskId
                      ? "点「签到」领取当天的积分；重复签到由上游判定，这里会如实显示结果。"
                      : "上游的任务清单里没有名称含 checkin 的项，可能活动已下线或改了字段。"
                    : checkin?.error || "点右上角「诊断」看上游原始回答"}
                </div>
              </div>
              <button
                className="btn primary"
                disabled={busy === "checkin" || !checkin?.ok || !checkin.taskId}
                onClick={() => void doCheckin()}
              >
                {busy === "checkin" ? "签到中…" : "签到"}
              </button>
            </div>
            {checkinNotice && <div className="ferry-note">{checkinNotice}</div>}
          </div>

          {probe && (
            <>
              <div className="section-head"><h2>诊断</h2></div>
              <div className="panel settings">
                <div className="row">
                  <div style={{ flex: 1 }}>
                    <div className="row-hint">
                      上游两条接口的原始回答。字段名变了，这里是第一手证据。
                    </div>
                  </div>
                  <button className="btn sm ghost" onClick={() => setProbe(null)}>关闭</button>
                </div>
                <pre
                  style={{
                    margin: 0,
                    padding: "10px 14px",
                    maxHeight: 320,
                    overflow: "auto",
                    fontSize: 12,
                    lineHeight: 1.5,
                    whiteSpace: "pre-wrap",
                    wordBreak: "break-all",
                  }}
                >
                  {probe}
                </pre>
              </div>
            </>
          )}

          <div className="ferry-note">
            登录态存在 <code>~/.wb-checkin/croli-accounts.json</code>（仅本人可读）。
            过期后主进程会先用 refresh token 自动续，续不上再回来点一次「网页登录」。
          </div>
        </>
      )}
    </>
  );
}
