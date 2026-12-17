import { useCallback, useEffect, useRef, useState } from "react";
import * as api from "../api";
import type {
  WbaiAccountEntry,
  WbaiCreditRow,
  WbaiCredits,
  WbaiModels,
  WbaiStatus,
  WbaiUsage,
  WbaiVerdict,
} from "../types";
import { ErrorList } from "./ErrorList";

const POLL_MS = 2500;
const LOG_POLL_MS = 6000;
/// 登录轮询比状态轮询快：用户点完浏览器授权回来，等 2 秒内就该看到「已登录」。
const LOGIN_POLL_MS = 2000;

/** 探测结论的中文口径。后端已经归好类，这里只负责显示与配色。 */
function verdictText(verdict?: WbaiVerdict | null): {
  text: string;
  tone: "ok" | "warn" | "danger" | "plain";
} {
  if (!verdict) {
    return { text: "未检测", tone: "plain" };
  }
  if (verdict.ok) {
    return { text: "可用", tone: "ok" };
  }
  switch (verdict.status) {
    case "not_allowed":
      return { text: "账号不支持", tone: "danger" };
    case "quota":
      return { text: "额度不足", tone: "danger" };
    case "rate_limit":
      return { text: "限流", tone: "warn" };
    case "timeout":
      return { text: "超时", tone: "warn" };
    case "unreachable":
      return { text: "连不上", tone: "danger" };
    case "no_login":
      return { text: "未登录", tone: "danger" };
    case "not_found":
      return { text: "无此模型", tone: "danger" };
    case "illegal":
      return { text: "被判非法", tone: "danger" };
    default:
      return { text: "不可用", tone: "danger" };
  }
}

function formatContext(tokens?: number | null): string {
  if (!tokens) {
    return "—";
  }
  if (tokens >= 1_000_000) {
    return `${Math.round(tokens / 100_000) / 10}M`;
  }
  return `${Math.round(tokens / 1000)}K`;
}

/** 余额从个位到几千，保留两位小数并加千分位便于扫读。 */
function formatAmount(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) {
    return "—";
  }
  return value.toLocaleString("zh-CN", {
    minimumFractionDigits: 0,
    maximumFractionDigits: 2,
  });
}

/** 额度恢复倒计时：时:分:秒，小时可超过 24。 */
function formatCountdown(ms: number): string {
  const total = Math.max(0, Math.floor(ms / 1000));
  const pad = (value: number) => String(value).padStart(2, "0");
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const seconds = total % 60;
  return `${pad(hours)}:${pad(minutes)}:${pad(seconds)}`;
}

/** 恢复时刻的短文案，只放进 title。 */
function formatResetTime(ms: number): string {
  const date = new Date(ms);
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${date.getMonth() + 1}-${date.getDate()} ${pad(date.getHours())}:${pad(
    date.getMinutes(),
  )}:${pad(date.getSeconds())}`;
}

/**
 * 国际版摆渡面板。
 *
 * 与「模型摆渡」并列但互不影响：那边借 opencode 的免费模型，这边借的是**国际版账号
 * 自己的模型额度**。两者端口不同，可以同时开。
 *
 * 交互照抄模型摆渡（状态轮询 + 日志轮询 + 一个 busy 状态管住所有按钮），
 * 登录照抄国内版账号登录（申请 → 打开系统浏览器 → 前端轮询），用户不需要学新东西。
 */
export default function WbaiPanel({
  active,
  onError,
}: {
  active: boolean;
  onError: (text: string) => void;
}) {
  const [status, setStatus] = useState<WbaiStatus | null>(null);
  /// 本机登录过的全部账号。和 status 一起刷，切换后立刻能看到新顺序。
  const [accounts, setAccounts] = useState<WbaiAccountEntry[]>([]);
  const [catalog, setCatalog] = useState<WbaiModels | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [logs, setLogs] = useState<string[]>([]);
  const [notice, setNotice] = useState<string | null>(null);
  /// 「模型摆渡」是否也在跑。两者可共存，但摆渡那套 node + opencode 很吃内存，
  /// 同时开着时得让用户看得见这件事，否则只会觉得「电脑怎么变卡了」。
  const [ferryOn, setFerryOn] = useState(false);
  /// 正在等待浏览器登录时的会话。为 null 表示没有进行中的登录。
  const [login, setLogin] = useState<{ id: string; expiresIn: number } | null>(null);
  /// 余额与用量都要发网络请求，点一次查一次，不挂在 2.5 秒的状态轮询上。
  const [credits, setCredits] = useState<WbaiCredits | null>(null);
  const [creditsBusy, setCreditsBusy] = useState(false);
  const [usage, setUsage] = useState<WbaiUsage | null>(null);
  const [usageBusy, setUsageBusy] = useState(false);
  /// 额度恢复倒计时每秒重算一次；只在当前页激活时走，切走就停。
  const [now, setNow] = useState(() => Date.now());
  const activeRef = useRef(active);
  activeRef.current = active;

  useEffect(() => {
    if (!active) {
      return;
    }
    setNow(Date.now());
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [active]);

  const pull = useCallback(async () => {
    try {
      const [next, info] = await Promise.all([api.wbaiStatus(), api.wbaiAccount()]);
      setStatus(next);
      setAccounts(info.accounts ?? []);
    } catch (error) {
      onError(String(error));
    }
  }, [onError]);

  /// 余额：一次查全部账号。只读接口，不消耗积分。
  const loadCredits = useCallback(async () => {
    setCreditsBusy(true);
    try {
      setCredits(await api.wbaiCredits());
    } catch (error) {
      onError(String(error));
    } finally {
      setCreditsBusy(false);
    }
  }, [onError]);

  /// 用量：最近 30 天逐请求明细，后端按日合并。
  const loadUsage = useCallback(async () => {
    setUsageBusy(true);
    try {
      setUsage(await api.wbaiUsage());
    } catch (error) {
      onError(String(error));
    } finally {
      setUsageBusy(false);
    }
  }, [onError]);

  /// 目录只在切页和操作后拉，不跟着 2.5 秒的状态轮询走。
  const pullCatalog = useCallback(async () => {
    try {
      setCatalog(await api.wbaiModels());
    } catch (error) {
      onError(String(error));
    }
    try {
      setFerryOn((await api.ferryStatus()).running === true);
    } catch {
      // 摆渡状态读不到不影响本页任何功能，静默当作没开。
    }
  }, [onError]);

  useEffect(() => {
    if (!active) {
      return;
    }
    pull();
    pullCatalog();
    loadCredits();
    loadUsage();
    const timer = window.setInterval(() => {
      if (activeRef.current) {
        pull();
      }
    }, POLL_MS);
    return () => window.clearInterval(timer);
  }, [active, pull, pullCatalog, loadCredits, loadUsage]);

  useEffect(() => {
    if (!active) {
      return;
    }
    let alive = true;
    const load = async () => {
      try {
        const tail = await api.wbaiLogs(80);
        if (alive) {
          setLogs(tail.lines ?? []);
        }
      } catch {
        // 日志读不到不是错误路径：面板其余部分照常工作。
      }
    };
    load();
    const timer = window.setInterval(load, LOG_POLL_MS);
    return () => {
      alive = false;
      window.clearInterval(timer);
    };
  }, [active]);

  // 登录轮询。只在有活跃会话时跑，登录一结束就停，不在后台空转。
  const loginId = login?.id ?? null;
  useEffect(() => {
    if (!loginId) {
      return;
    }
    let alive = true;
    const tick = async () => {
      try {
        const poll = await api.wbaiLoginPoll(loginId);
        if (!alive) {
          return;
        }
        if (!poll.done) {
          setLogin((prev) => (prev ? { ...prev, expiresIn: poll.expiresIn } : prev));
          return;
        }
        setLogin(null);
        if (poll.status === "ok") {
          setNotice(poll.account ? `已登录 ${poll.account}` : "已登录");
          await pull();
          void loadCredits();
          void loadUsage();
        } else {
          onError(poll.error ?? "登录失败");
        }
      } catch (error) {
        if (alive) {
          onError(String(error));
        }
      }
    };
    tick();
    const timer = window.setInterval(tick, LOGIN_POLL_MS);
    return () => {
      alive = false;
      window.clearInterval(timer);
    };
  }, [loginId, pull, loadCredits, loadUsage, onError]);

  const run = async (name: string, action: () => Promise<unknown>) => {
    setBusy(name);
    setNotice(null);
    try {
      await action();
      await Promise.all([pull(), pullCatalog()]);
      // 账号集合变了（切换 / 移除 / 退出）才重查余额与用量；只改模型勾选时不必。
      if (/^(switch|remove|logout)/.test(name)) {
        void loadCredits();
        void loadUsage();
      }
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  };

  const startLogin = async () => {
    setBusy("login");
    setNotice(null);
    try {
      const started = await api.wbaiLoginStart();
      await api.wbaiLoginOpen(started.loginId);
      setLogin({ id: started.loginId, expiresIn: started.expiresIn });
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  };

  const cancelLogin = async () => {
    if (!login) {
      return;
    }
    try {
      await api.wbaiLoginCancel(login.id);
    } catch {
      // 取消失败无所谓：服务端超时后会话自己会结束。
    }
    setLogin(null);
  };

  /** 手动签到全部账号。自动签到（启动 + 每日兜底）不需要点这里。 */
  const checkin = async () => {
    setBusy("checkin");
    setNotice(null);
    try {
      const result = await api.wbaiCheckin();
      if (result.skipped) {
        setNotice(result.message ?? "没有可签到的账号");
      } else {
        const items = result.items ?? [];
        const already = items.filter((item) => item.result === "already").length;
        if (items.length > 0 && already === items.length) {
          setNotice("今日都已签到，不重复签到");
        } else {
          const detail = items
            .map((item) => `${item.label ?? "账号"}：${item.message ?? "—"}`)
            .join("；");
          setNotice(`签到 ${result.succeeded}/${result.total}${detail ? ` · ${detail}` : ""}`);
        }
      }
      await Promise.all([pull(), loadUsage()]);
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  };

  const probe = async (scope: "all" | "selected", force: boolean) => {
    setBusy(scope === "all" ? "probe-all" : "probe");
    setNotice(null);
    try {
      const result = await api.wbaiProbe(scope, force);
      if (result.ok === false) {
        throw new Error(result.error ?? "检测失败");
      }
      const list = Object.values(result.results ?? {});
      const passed = list.filter((verdict) => verdict.ok).length;
      setNotice(`检测 ${list.length} 个模型：${passed} 个可用`);
      await Promise.all([pull(), pullCatalog()]);
    } catch (error) {
      onError(String(error));
    } finally {
      setBusy(null);
    }
  };

  const loggedIn = status?.loggedIn === true;
  const running = status?.running === true;
  const models = catalog?.models ?? [];
  const selected = catalog?.selected ?? 0;

  const creditRows = credits?.items ?? [];
  const remainTotal = creditRows.reduce(
    (sum, row) => sum + (row.ok ? row.remain ?? 0 : 0),
    0,
  );
  const todayRequests = usage?.counts?.today ?? 0;
  const recentDays = (usage?.days ?? []).slice(-14);
  const maxCount = Math.max(...recentDays.map((day) => day.count), 1);
  const creditSum = (usage?.days ?? []).reduce((sum, day) => sum + day.credit, 0);
  const creditsReady = creditRows.some((row) => row.ok);
  const pendingAccounts = accounts.filter((item) => !item.checkedToday);
  const allCheckedIn = accounts.length > 0 && pendingAccounts.length === 0;
  const autoRoute = status?.autoRoute === true;
  const creditOf = (id: string): WbaiCreditRow | null =>
    creditRows.find((row) => row.id === id) ?? null;
  const creditLabel = (id: string): string => {
    if (creditsBusy) {
      return "查询中";
    }
    const row = creditOf(id);
    if (!row) {
      return "查余额";
    }
    return row.ok ? `剩余 ${formatAmount(row.remain)}` : "查询失败";
  };
  const creditTone = (id: string): string => {
    const row = creditOf(id);
    return row && !row.ok ? " danger" : "";
  };

  return (
    <>
      <div className="ferry-head">
        <div>
          <div className="ferry-title">
            <span className={`dot ${running ? "ok" : loggedIn ? "warn" : "plain"}`} />
            {running ? "workbuddyAI 服务运行中" : loggedIn ? "已登录，服务未启动" : "未登录账号"}
          </div>
          <div className="ferry-sub">
            {running
              ? `${status?.endpoint ?? ""} · ${status?.account ?? "未知账号"}${autoRoute ? " · 自动路由已开" : ""}`
              : loggedIn
                ? "启动后只监听 127.0.0.1；不启动时不占用任何端口"
                : "登录后即可把 workbuddyAI 的模型接进国内版，国内账户与积分都不受影响"}
            {catalog
              ? ` · 共 ${catalog.total} 个模型 · ${catalog.free} 个免费 · 已选 ${catalog.selected}`
              : null}
          </div>
        </div>
        <div className="ferry-actions">
          {running ? (
            <button
              className="btn sm"
              disabled={busy !== null}
              onClick={() => run("stop", api.wbaiStop)}
            >
              {busy === "stop" && <span className="spin" />}
              停止
            </button>
          ) : (
            <button
              className="btn sm primary"
              disabled={busy !== null || !loggedIn}
              onClick={() => run("start", api.wbaiStart)}
            >
              {busy === "start" && <span className="spin" />}
              {busy === "start" ? "启动中" : "启动"}
            </button>
          )}
        </div>
      </div>

      <div className="overview">
        <div className="stat">
          <div className="value">{accounts.length}</div>
          <div className="label">账号总数</div>
        </div>
        <div className="stat">
          <div className="value">{creditsReady ? formatAmount(remainTotal) : "—"}</div>
          <div className="label">
            <span className="dot ok" />
            剩余额度
          </div>
        </div>
        <div className="stat">
          <div className="value">{usage ? todayRequests : "—"}</div>
          <div className="label">今日请求</div>
        </div>
        <div className="spacer" />
        <div className="ov-actions">
          <button
            className="btn"
            onClick={loadCredits}
            disabled={creditsBusy || accounts.length === 0}
            title="查询所有账号的余额（只读，不消耗额度）"
          >
            {creditsBusy && <span className="spin" />}
            {creditsBusy ? "查询中" : "刷新余额"}
          </button>
          <button
            className="btn"
            onClick={loadUsage}
            disabled={usageBusy || accounts.length === 0}
            title="拉取最近 30 天的逐请求记录，本地按日汇总"
          >
            {usageBusy && <span className="spin" />}
            {usageBusy ? "查询中" : "刷新用量"}
          </button>
          <button
            className="btn"
            onClick={checkin}
            disabled={busy !== null || accounts.length === 0 || allCheckedIn}
            title={
              allCheckedIn
                ? "今日全部账号已签到，不能重复签到"
                : "给还没签到的 workbuddyAI 账号签到（每日自动也会签）"
            }
          >
            {busy === "checkin" && <span className="spin" />}
            {busy === "checkin"
              ? "签到中"
              : allCheckedIn
                ? "今日已签"
                : pendingAccounts.length > 0 && pendingAccounts.length < accounts.length
                  ? `今日签到 ${pendingAccounts.length}`
                  : "今日签到"}
          </button>
        </div>
      </div>

      {notice && <div className="ferry-note">{notice}</div>}

      {running && ferryOn && (
        <div className="ferry-note">
          「openCode」也在运行。实测占用：它那套 Node 与 opencode 加起来约 860 MB，
          本模块全在应用进程内、不新增进程（应用整体约 100 MB）。两个转发口各占一个端口
          （41980 / 8799），互不抢占；内存真紧张时先停 openCode，不必停这个。
        </div>
      )}

      <div className="section-head">
        <h2>账号</h2>
        {accounts.length > 1 && (
          <span className="sub">已登录 {accounts.length} 个 · 切换只影响之后的请求</span>
        )}
      </div>
      <div className="panel settings">
        <div className="row">
          <div>
            <div className="row-label">自动路由</div>
            <div className="row-hint">
              正在用的账号额度用尽或被限流时，自动换到下一个账号重试这次请求，并把它设为「使用中」——
              重试发生在数据开始返回之前，客户端无感；下一个也用尽就继续顺延。关闭时只用手动选中的账号。
            </div>
          </div>
          <button
            className="switch"
            data-on={autoRoute}
            aria-label="自动路由"
            title={autoRoute ? "已开启：额度用尽自动切下一个账号" : "已关闭：只用手动选中的账号"}
            disabled={busy !== null || accounts.length === 0}
            onClick={() => run("auto-route", () => api.wbaiAutoRoute(!autoRoute))}
          />
        </div>
        {accounts.map((item) => (
          <div className="row" key={item.id}>
            <div>
              <div className="row-label">
                {item.account ?? "未知账号"}
                {item.current && <span className="pill ok acct-badge">使用中</span>}
                {item.expired && <span className="pill danger acct-badge">已过期</span>}
                {creditOf(item.id)?.ok && creditOf(item.id)?.planName && (
                  <span
                    className="pill acct-badge"
                    title={[
                      `套餐：${creditOf(item.id)?.planName}`,
                      creditOf(item.id)?.planExpiresAt
                        ? `${(creditOf(item.id)?.planExpiresAt ?? "").slice(0, 10)} 到期`
                        : null,
                      creditOf(item.id)?.planAutoRenew === true
                        ? "自动续费"
                        : creditOf(item.id)?.planAutoRenew === false
                          ? "不自动续费"
                          : null,
                    ]
                      .filter(Boolean)
                      .join(" · ")}
                  >
                    {creditOf(item.id)?.planName}
                  </span>
                )}
                {item.checkedToday ? (
                  <span className="pill ok acct-badge" title="今日已签到，不会重复签到">
                    今日已签
                  </span>
                ) : item.checkinFailedToday ? (
                  <span
                    className="pill danger acct-badge"
                    title={item.lastCheckinMessage ?? "今日签到失败，可重试"}
                  >
                    签到失败
                  </span>
                ) : (
                  <span className="pill warn acct-badge">待签到</span>
                )}
              </div>
              <div className="row-hint">
                {item.expired
                  ? "令牌已过期，要用这个账号得先移除再重新登录一次"
                  : item.remainingDays != null
                    ? `令牌还剩约 ${item.remainingDays} 天${item.hasRefresh ? "，到期前会自动续期" : "，没有续期凭据"}`
                    : "令牌有效期未知"}
              </div>
            </div>
            <div className="acct-actions">
              <button
                className={`btn sm credits${creditTone(item.id)}`}
                disabled={busy !== null || creditsBusy}
                onClick={loadCredits}
                title={
                  creditsBusy
                    ? "正在查询余额"
                    : creditOf(item.id)?.message || "查询这个账号的余额（只读，不消耗额度）"
                }
              >
                {creditsBusy && <span className="spin" />}
                {creditLabel(item.id)}
              </button>
              {item.current ? (
                <button
                  className="btn sm"
                  disabled={busy !== null}
                  onClick={() => run("logout", () => api.wbaiLogout())}
                >
                  {busy === "logout" && <span className="spin" />}
                  退出
                </button>
              ) : (
                <>
                  <button
                    className="btn sm primary"
                    disabled={busy !== null}
                    onClick={() =>
                      run(`switch:${item.id}`, () => api.wbaiSwitchAccount(item.id))
                    }
                  >
                    {busy === `switch:${item.id}` && <span className="spin" />}
                    切换
                  </button>
                  <button
                    className="btn sm"
                    disabled={busy !== null}
                    onClick={() =>
                      run(`remove:${item.id}`, () => api.wbaiRemoveAccount(item.id))
                    }
                  >
                    {busy === `remove:${item.id}` && <span className="spin" />}
                    移除
                  </button>
                </>
              )}
            </div>
          </div>
        ))}

        <div className="row">
          <div>
            <div className="row-label">{login ? "等待浏览器登录" : "添加账号"}</div>
            <div className="row-hint">
              {login
                ? `登录页已在系统浏览器打开，完成后会自动加入列表并切过去。剩余 ${login.expiresIn} 秒。`
                : accounts.length > 0
                  ? "再登一个账号，登完自动切换，随时可以切回来。多个账号互不影响，也不会把官方客户端挤下线。"
                  : "点右侧按钮会在浏览器打开 workbuddyAI 登录页。这一步只需要你的账号密码，不需要任何客户端里的文件。"}
            </div>
            {!login && accounts.length === 0 && (
              <div className="path">登录态只存在本机，权限 0600；可以同时保存多个账号。</div>
            )}
          </div>
          {login ? (
            <button className="btn sm" disabled={busy !== null} onClick={cancelLogin}>
              取消
            </button>
          ) : (
            <button className="btn sm primary" disabled={busy !== null} onClick={startLogin}>
              {busy === "login" && <span className="spin" />}
              {accounts.length > 0 ? "添加账号" : "登录账号"}
            </button>
          )}
        </div>
        <div className="row">
          <div>
            <div className="row-label">转发地址</div>
            <div className="row-hint">
              {running ? status?.endpoint ?? "—" : "服务未启动时这个地址不可用"}
            </div>
            <div className="path">{status?.dataDir ?? "—"}</div>
          </div>
        </div>
      </div>

      <div className="section-head">
        <h2>请求趋势</h2>
        <span className="sub">最近 30 天 · 按请求次数统计</span>
      </div>
      <div className="panel">
        {!usage || usage.days.length === 0 ? (
          <div className="empty">
            <div className="hint">
              {usageBusy
                ? "正在拉取用量…"
                : usage?.message || "还没有用量数据，点上方「刷新用量」拉取最近 30 天记录"}
            </div>
          </div>
        ) : (
          <div className="trend">
            <div className="trend-stats">
              <div className="trend-stat">
                <div className="value">{todayRequests}</div>
                <div className="label">今日请求</div>
              </div>
              <div className="trend-stat">
                <div className="value">{usage.counts?.week ?? 0}</div>
                <div className="label">近 7 天</div>
              </div>
              <div className="trend-stat">
                <div className="value">{usage.counts?.month ?? 0}</div>
                <div className="label">近 30 天</div>
              </div>
            </div>

            <div className="trend-bars">
              {recentDays.map((day) => (
                <div
                  className="trend-col"
                  key={day.date}
                  title={`${day.date}：${day.count} 次请求 · ${formatAmount(day.credit)} credit`}
                >
                  <div
                    className={`trend-bar${day.count > 0 ? "" : " zero"}`}
                    style={{ height: `${Math.max(2, (day.count / maxCount) * 100)}%` }}
                  />
                </div>
              ))}
            </div>
            <div className="trend-axis">
              {recentDays.map((day, index) => (
                <span key={day.date}>{index % 3 === 0 ? day.date.slice(5) : ""}</span>
              ))}
            </div>

            <div className="trend-rows">
              <div className="trend-row head">
                <span className="who">账号</span>
                <span className="num">今日</span>
                <span className="num">7 日</span>
                <span className="num">30 日</span>
              </div>
              {usage.accounts.map((row) => (
                <div className="trend-row" key={row.id ?? ""}>
                  <span className="who">{row.label ?? row.id ?? "—"}</span>
                  <span className="num">{row.ok ? row.today : "—"}</span>
                  <span className="num">{row.ok ? row.week : "—"}</span>
                  <span className="num">{row.ok ? row.month : "—"}</span>
                </div>
              ))}
            </div>

            <div className="path" style={{ marginTop: 8 }}>
              免费模型不计费，30 天 credit 合计只有 {formatAmount(creditSum)}，
              所以这张图按请求条数看活跃度；单日最高的那天不代表最贵。
            </div>
          </div>
        )}
      </div>

      <div className="section-head">
        <h2>模型</h2>
        <span className="sub">{catalog?.source ?? "正在读取模型目录…"}</span>
      </div>

      <div className="panel">
        {models.length === 0 ? (
          <div className="empty">
            <div className="hint">正在读取模型目录…</div>
          </div>
        ) : (
          <div className="ferry-list">
            <div className="ferry-row head">
              <span className="who">模型</span>
              <span className="num">倍率</span>
              <span className="num">上下文</span>
              <span className="state">状态</span>
              <span className="switch-cell">导入</span>
            </div>
            {models.map((model) => {
              const info = verdictText(model.verdict);
              // 免费额度用尽（上游 429 + resetAt）：状态列直接显示恢复倒计时。
              const resetAt = model.verdict?.resetAt ?? null;
              const counting = model.verdict?.ok === false && resetAt != null;
              const left = resetAt != null ? resetAt - now : 0;
              const stateText = counting
                ? left > 0
                  ? `恢复 ${formatCountdown(left)}`
                  : "可重试"
                : info.text;
              const stateTone = counting ? (left > 0 ? "danger" : "warn") : info.tone;
              const stateTitle = counting
                ? left > 0
                  ? `免费额度已用完，预计 ${formatResetTime(resetAt!)} 恢复${
                      model.verdict?.error ? `（${model.verdict.error}）` : ""
                    }`
                  : "恢复时间已到，点下方「检测勾选」重新探测"
                : model.verdict?.error ?? "";
              return (
                <div className="ferry-row" key={model.id}>
                  <span className="who">
                    <span className="ferry-name">{model.name}</span>
                    {model.free && <span className="ferry-tag">免费</span>}
                    {!model.tools && <span className="ferry-tag quiet">无工具</span>}
                    {model.images && <span className="ferry-tag quiet">图片</span>}
                    {model.observed?.limit != null && (
                      <span
                        className="ferry-tag quiet"
                        title={`撞限反推：撞限时当天已用 ${model.observed.limit} 条（样本 ${
                          model.observed.samples
                        } 次，${model.observed.consistent ? "一致" : "不一致，可能不按条数计"}）`}
                      >
                        上限约 {model.observed.limit} 条
                      </span>
                    )}
                  </span>
                  <span className="num">{model.credits}</span>
                  <span className="num">{formatContext(model.input)}</span>
                  <span className={`state ${stateTone}`} title={stateTitle}>
                    {stateText}
                  </span>
                  <span className="switch-cell">
                    <button
                      className="switch tiny"
                      data-on={model.selected}
                      aria-label={`切换 ${model.name}`}
                      disabled={busy !== null}
                      onClick={() =>
                        run(`sel:${model.id}`, () => api.wbaiSelection(model.id, !model.selected))
                      }
                    />
                  </span>
                </div>
              );
            })}
          </div>
        )}
      </div>

      <div className="ferry-actions" style={{ marginTop: 10 }}>
        <button className="btn sm" disabled={busy !== null} onClick={() => pullCatalog()}>
          刷新目录
        </button>
        <button
          className="btn sm"
          disabled={busy !== null || selected === 0}
          onClick={() => probe("selected", false)}
          title="只测已勾选的模型，10 分钟内的结论直接用缓存"
        >
          {busy === "probe" && <span className="spin" />}
          检测勾选
        </button>
        <button
          className="btn sm"
          disabled={busy !== null || models.length === 0}
          onClick={() => probe("all", true)}
          title="强制重测全部模型：忽略缓存，一眼看清哪些真能用"
        >
          {busy === "probe-all" && <span className="spin" />}
          检测全部
        </button>
      </div>

      <div className="path" style={{ marginTop: 8 }}>
        检测会真的调用一次模型（约 16 token）：免费模型不花积分，付费模型只花很少。
        结论缓存 10 分钟，「检测全部」会忽略缓存重测。
      </div>

      <div className="path" style={{ marginTop: 4 }}>
        撞限反推：官方不公布额度数值。撞到上限（6004 / resetAt）时，会当场回查该账号当天这个模型
        已用的条数，把「撞限时已用条数」记为样本；多次样本一致才在模型行显示「上限约 N 条」，
        不一致会提示可能不按条数计。
      </div>

      {selected > 0 && catalog && catalog.ready === 0 && (
        <div className="ferry-note">
          还没检测过。倍率为「免费」的模型也不一定都能用 —— 上游会按账号类型放行，
          点一次「检测勾选」就能把不能用的挑出来，避免导进去后发现调不通。
        </div>
      )}

      <div className="section-head">
        <h2>接入国内版</h2>
      </div>
      <div className="panel settings">
        <div className="row">
          <div>
            <div className="row-label">写入模型列表</div>
            <div className="row-hint">
              把勾选的 {selected} 个模型写进国内版的模型配置，每个模型一条，可以单独启用。
              只增删本模块自己标记过的条目，你自己加的模型一条都不改。写完需要完全退出并重开国内版才生效。
            </div>
          </div>
          <button
            className="btn sm"
            disabled={busy !== null || selected === 0}
            onClick={() =>
              run("import", async () => {
                const result = await api.wbaiImport();
                if (result.ok === false) {
                  throw new Error(result.error ?? "写入失败");
                }
                const skipped = result.skipped?.length
                  ? `，跳过 ${result.skipped.length} 个（id 和你已有配置冲突）`
                  : "";
                setNotice(`已写入 ${result.count ?? 0} 个模型${skipped}`);
              })
            }
          >
            {busy === "import" && <span className="spin" />}
            导入 {selected} 个
          </button>
        </div>
        <div className="row">
          <div>
            <div className="row-label">它和「openCode」的关系</div>
            <div className="row-hint">
              openCode 借的是 opencode 的免费模型，要跑 Node 子进程（实测 Node 179 MB + opencode 678 MB）；
              这里全部在本进程内完成，不起子进程，实测不给应用增加可观测的内存。两者端口不同
              （41980 / 8799），可以同时开。
            </div>
          </div>
        </div>
        <div className="row">
          <div>
            <div className="row-label">模型目录来源</div>
            <div className="row-hint">
              读的是 workbuddyAI 客户端自己缓存的产品配置（含积分倍率与能力位），不联网、不解密。
              官方上下架模型或你换套餐，打开一次 workbuddyAI 客户端再点「刷新目录」就会跟着变。
            </div>
            <div className="path">{catalog?.catalogDir ?? "—"}</div>
          </div>
        </div>
      </div>

      <div className="section-head">
        <h2>运行日志</h2>
        <span className="sub">{logs.length} 行</span>
      </div>
      <div className="panel logs">
        {logs.length === 0 ? (
          <div className="empty">
            <div className="hint">{running ? "还没有日志" : "启动后这里会显示转发与登录的日志"}</div>
          </div>
        ) : (
          logs.map((line, index) => (
            <div className="log raw" key={`${index}-${line.slice(0, 16)}`}>
              {line}
            </div>
          ))
        )}
      </div>

      <ErrorList channel="wbai" active={active} />
    </>
  );
}
