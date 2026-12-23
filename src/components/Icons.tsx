import type { ThemeMode } from "../theme";

/**
 * 侧栏图标：统一 16×16、1.6 描边、圆头圆角，贴近 SF Symbols 的观感。
 * 只画轮廓不填色，深浅两套外观共用同一份路径 —— 颜色由 currentColor 交给 CSS。
 *
 * 选形原则：一个名字只取「它到底是什么」的那一件东西，不画会歧义的组合。
 * 之前「本地 AI 监控」用芯片，16px 下射线看成太阳；「openCode」用双向箭头，
 * 看成同步而不是代码。现在按名字直取：
 *   workbuddy → 人形 + 对勾（账号 + 签到）
 *   本地 AI 监控 → 屏幕 + 波形（监视本机服务）
 *   openCode → 尖括号（代码）
 *   workbuddyAI → 地球（国际区）
 *   Any → 插头（接任意上游）
 *   OrcaTerm → 终端窗口
 *   豆包 → 对话泡
 *   Antigravity → 上升箭头（反重力）
 *   Loomy → 四角星（讯飞星火额度）
 */

type IconName =
  | "checkin"
  | "ai"
  | "ferry"
  | "wbai"
  | "freehub"
  | "orcaterm"
  | "doubao"
  | "antigravity"
  | "loomy"
  | "croli"
  | "maas"
  | "megaseek";

const PATHS: Record<IconName, React.ReactNode> = {
  // 人形 + 对勾：账号签到
  checkin: (
    <>
      <circle cx="10.4" cy="8.2" r="3.5" />
      <path d="M4 19.6c0-3.4 2.9-5.6 6.4-5.6 1.3 0 2.4.3 3.3.9" />
      <path d="m14.4 18.6 1.9 1.9 3.7-4.1" />
    </>
  ),
  // 屏幕 + 波形：本地 AI 监控
  ai: (
    <>
      <rect x="3.2" y="4.8" width="17.6" height="12.2" rx="2.4" />
      <path d="M6.6 11.6h2.5l1.5-3 2.1 5.6 1.5-2.6h3.4" />
      <path d="M9.6 20.4h4.8" />
    </>
  ),
  // 尖括号：openCode
  ferry: (
    <>
      <path d="m8.8 8.4-3.9 3.6 3.9 3.6" />
      <path d="m15.2 8.4 3.9 3.6-3.9 3.6" />
      <path d="m13.2 6.6-2.6 10.8" />
    </>
  ),
  // 地球：workbuddyAI（国际区）
  wbai: (
    <>
      <circle cx="12" cy="12" r="8.2" />
      <path d="M3.8 12h16.4" />
      <path d="M12 3.8c2.2 2.3 3.4 5.1 3.4 8.2s-1.2 5.9-3.4 8.2c-2.2-2.3-3.4-5.1-3.4-8.2S9.8 6.1 12 3.8Z" />
    </>
  ),
  // 插头：Any（接任意 OpenAI 兼容上游）
  freehub: (
    <>
      <path d="M9 3.8v4.4M15 3.8v4.4" />
      <path d="M6.6 8.2h10.8v3.6a5.4 5.4 0 0 1-10.8 0Z" />
      <path d="M12 17.2v3.2" />
    </>
  ),
  // 终端窗口
  orcaterm: (
    <>
      <rect x="3.4" y="4.8" width="17.2" height="14.4" rx="2.6" />
      <path d="m7.6 9.8 2.6 2.6-2.6 2.6" />
      <path d="M12.8 15.2h3.6" />
    </>
  ),
  // 对话泡：豆包
  doubao: (
    <>
      <path d="M4.4 8.4a3.8 3.8 0 0 1 3.8-3.8h7.6a3.8 3.8 0 0 1 3.8 3.8v4.6a3.8 3.8 0 0 1-3.8 3.8h-4.7L7 20.2v-3.6a3.8 3.8 0 0 1-2.6-3.6Z" />
      <path d="M9 10.9h.01M12 10.9h.01M15 10.9h.01" />
    </>
  ),
  // 上升箭头：Antigravity（反重力）
  antigravity: (
    <>
      <path d="M12 4.4v11" />
      <path d="m7.9 11.4 4.1-4.2 4.1 4.2" />
      <path d="M4.8 19.4h14.4" />
    </>
  ),
  // 四角星：Loomy（讯飞星火额度）
  loomy: (
    <>
      <path d="M12 3.4 13.9 9.3 19.8 11.2 13.9 13.1 12 19 10.1 13.1 4.2 11.2 10.1 9.3Z" />
    </>
  ),
  // 三层叠片：Croli 里多条通道汇到一处
  croli: (
    <>
      <path d="M12 3.8 20.2 8.2 12 12.6 3.8 8.2Z" />
      <path d="m3.8 12.4 8.2 4.4 8.2-4.4" />
      <path d="m3.8 16.6 8.2 4.4 8.2-4.4" />
    </>
  ),
  // 硬币叠：蚂蚁数科 MaaS（Credit 额度）
  maas: (
    <>
      <ellipse cx="12" cy="6.8" rx="6.4" ry="2.6" />
      <path d="M5.6 6.8v4.4c0 1.4 2.9 2.6 6.4 2.6s6.4-1.2 6.4-2.6V6.8" />
      <path d="M5.6 11.2v4.4c0 1.4 2.9 2.6 6.4 2.6s6.4-1.2 6.4-2.6v-4.4" />
    </>
  ),
  // 闪电：MegaSeek（每日免费 Token 额度）
  megaseek: (
    <>
      <path d="M13.2 3.4 6.4 13.2h4.8l-.6 7.4 6.8-9.8h-4.8Z" />
    </>
  ),
};

export function NavIcon({ name }: { name: IconName }) {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.6"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      {PATHS[name]}
    </svg>
  );
}

/** 外观分段控件的图标：自动 / 浅色 / 深色 */
export function ThemeIcon({ mode }: { mode: ThemeMode }) {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.7"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      {mode === "auto" ? (
        <>
          <circle cx="12" cy="12" r="7.6" />
          <path d="M12 4.4a7.6 7.6 0 0 0 0 15.2Z" fill="currentColor" stroke="none" />
        </>
      ) : mode === "light" ? (
        <>
          <circle cx="12" cy="12" r="4.2" />
          <path d="M12 2.8v2.2M12 19v2.2M4.6 12H2.4M21.6 12h-2.2M6.1 6.1 4.5 4.5M19.5 19.5l-1.6-1.6M17.9 6.1l1.6-1.6M4.5 19.5l1.6-1.6" />
        </>
      ) : (
        <path d="M20.4 14.6A8.4 8.4 0 1 1 9.4 3.6a6.6 6.6 0 0 0 11 11Z" />
      )}
    </svg>
  );
}
