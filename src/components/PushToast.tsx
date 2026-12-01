import { useEffect } from "react";
import type { ModelError } from "../types";
import { channelLabel, clockOf, verdict } from "./ErrorList";

/** 浮层里的一条。`key` 由 App 生成：同一秒内的多条也不会撞。 */
export interface PushItem {
  key: string;
  error: ModelError;
}

/** 停在屏幕上多久。太短看不清，太长连续报错会堆一屏。 */
const LINGER_MS = 8000;

/**
 * 右上角的推送式提醒。
 *
 * 用「推送」而不是模态：报错是「刚才那次请求没成」，不该拦住用户正在做的事。
 * 点一下卡片直接跳到对应页面看完整列表，不点就在 8 秒后自己收起。
 * 位置在标题栏下方 —— 压到标题栏上会盖住标题和右侧按钮。
 */
export function PushToast({
  items,
  onOpen,
  onDismiss,
}: {
  items: PushItem[];
  onOpen: (error: ModelError) => void;
  onDismiss: (key: string) => void;
}) {
  if (!items.length) return null;
  return (
    <div className="push-stack" role="status" aria-live="polite">
      {items.map((item) => (
        <PushCard
          key={item.key}
          item={item}
          onOpen={() => onOpen(item.error)}
          onDismiss={() => onDismiss(item.key)}
        />
      ))}
    </div>
  );
}

function PushCard({
  item,
  onOpen,
  onDismiss,
}: {
  item: PushItem;
  onOpen: () => void;
  onDismiss: () => void;
}) {
  const { error } = item;
  const view = verdict(error);

  // 每条自己计时：新来的不该把旧卡片的倒计时重置掉。
  useEffect(() => {
    const timer = window.setTimeout(onDismiss, LINGER_MS);
    return () => window.clearTimeout(timer);
  }, [onDismiss]);

  return (
    <div className={`push-card ${view.tone}`}>
      <button className="push-main" onClick={onOpen} title="点一下跳到对应页面">
        <div className="push-top">
          <span className={`errbox-tag ${view.tone}`}>
            {error.status > 0 ? error.status : "中断"}
          </span>
          <b>{channelLabel(error.channel)}</b>
          <span className="push-time">{clockOf(error.ts)}</span>
        </div>
        <p className="push-model">
          {error.source}
          {error.model ? ` · ${error.model}` : ""}
          {error.count > 1 ? ` · 第 ${error.count} 次` : ""}
        </p>
        <p className="push-msg">{error.message}</p>
      </button>
      <button className="push-close" onClick={onDismiss} aria-label="关闭这条提醒">
        ×
      </button>
    </div>
  );
}
