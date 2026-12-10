import { useCallback, useEffect, useState } from "react";
import type { ModelError } from "../types";
import * as api from "../api";

/**
 * 渠道 → 页面标题 / 对应 tab。
 *
 * 「用的是哪类模型，就报错在哪里」：同一个 tab 常量前端多处要用，这里只做映射，
 * 不 import App 的 Tab 类型（会绕成循环依赖）。
 */
export const CHANNEL_META: Record<string, { label: string; tab: string }> = {
  wbai: { label: "workbuddyAI", tab: "wbai" },
  custom: { label: "Any", tab: "freehub" },
  doubao: { label: "豆包", tab: "doubao" },
  orcaterm: { label: "OrcaTerm", tab: "orcaterm" },
  antigravity: { label: "Antigravity", tab: "antigravity" },
  loomy: { label: "Loomy", tab: "loomy" },
};

export function channelLabel(channel: string): string {
  return CHANNEL_META[channel]?.label ?? channel;
}

export function channelTab(channel: string): string {
  return CHANNEL_META[channel]?.tab ?? "freehub";
}

/** 状态码 → 一句话 + 颜色档：401/403 要用户动手，429 只能等，其余当上游故障。 */
export function verdict(error: ModelError): { text: string; tone: "danger" | "warn" } {
  if (error.status === 401 || error.status === 403) {
    return { text: "需要重新登录 / 凭据失效", tone: "danger" };
  }
  if (error.status === 429) {
    return { text: "额度或限流", tone: "warn" };
  }
  if (error.status === 0) {
    return { text: "连接中断", tone: "warn" };
  }
  if (error.status >= 500) {
    return { text: "上游故障", tone: "danger" };
  }
  return { text: `上游 ${error.status}`, tone: "warn" };
}

export function clockOf(ts: number): string {
  const date = new Date(ts);
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

/**
 * 某个页面的「最近报错」。
 *
 * 自己拉、自己轮询：面板是条件渲染的，同一时刻只会有一个在跑，不必把数据从 App 一路传下来。
 * 拿不到（后端没这个命令 / 网关离线）就当没有错误，绝不打扰页面本身的渲染。
 */
export function ErrorList({ channel, active = true }: { channel: string; active?: boolean }) {
  const [list, setList] = useState<ModelError[]>([]);
  const [open, setOpen] = useState(true);

  const refresh = useCallback(async () => {
    try {
      const { errors } = await api.errorsRecent(60);
      setList(errors.filter((item) => item.channel === channel));
    } catch {
      // 记录拿不到不影响面板本身
    }
  }, [channel]);

  useEffect(() => {
    if (!active) return;
    void refresh();
    const timer = window.setInterval(() => void refresh(), 6000);
    return () => window.clearInterval(timer);
  }, [active, refresh]);

  if (!list.length) return null;

  const total = list.reduce((sum, item) => sum + item.count, 0);

  return (
    <div className="errbox">
      <button className="errbox-head" onClick={() => setOpen((value) => !value)}>
        <span className="errbox-title">最近报错</span>
        <span className="errbox-sub">
          {list.length} 条 · 共 {total} 次 · 最新 {clockOf(list[0].ts)}
        </span>
        <span className="errbox-toggle">{open ? "收起" : "展开"}</span>
      </button>
      {open && (
        <div className="errbox-list">
          {list.slice(0, 8).map((item) => {
            const view = verdict(item);
            return (
              <div className="errbox-row" key={`${item.channel}-${item.id}-${item.ts}`}>
                <div className="errbox-line">
                  <span className={`errbox-tag ${view.tone}`}>
                    {item.status > 0 ? item.status : "中断"}
                  </span>
                  <b>{item.source}</b>
                  {item.model && <code>{item.model}</code>}
                  <span className="errbox-time">{clockOf(item.ts)}</span>
                  {item.count > 1 && <span className="errbox-times">×{item.count}</span>}
                </div>
                <p className="errbox-msg">{item.message}</p>
                <p className="errbox-hint">{view.text}</p>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
