import { useCallback, useEffect, useState } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";

/**
 * 外观模式：跟随系统 / 浅色 / 深色。
 *
 * 三态而不是两态，是因为「跟随系统」和「手动选浅色」在系统是深色时必须给出
 * 不同结果 —— 只存一个布尔值就没法表达。存储里只存这个模式，
 * 真正的明暗由 `resolve()` 现算后写到 <html data-theme>，CSS 只认这一个属性。
 */
export type ThemeMode = "auto" | "light" | "dark";

export const THEME_MODES: { mode: ThemeMode; label: string; hint: string }[] = [
  { mode: "auto", label: "自动", hint: "跟随系统外观" },
  { mode: "light", label: "浅色", hint: "始终使用浅色" },
  { mode: "dark", label: "深色", hint: "始终使用深色" },
];

const STORAGE_KEY = "wb.theme.mode";

function isMode(v: unknown): v is ThemeMode {
  return v === "auto" || v === "light" || v === "dark";
}

/** 读已保存的模式。读不到或值不合法一律回落到 auto。 */
export function readMode(): ThemeMode {
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY);
    return isMode(raw) ? raw : "auto";
  } catch {
    return "auto";
  }
}

function systemPrefersDark(): boolean {
  try {
    return window.matchMedia("(prefers-color-scheme: dark)").matches;
  } catch {
    return false;
  }
}

/** 模式 → 实际明暗。auto 时问系统。 */
export function resolveMode(mode: ThemeMode): "light" | "dark" {
  if (mode === "auto") return systemPrefersDark() ? "dark" : "light";
  return mode;
}

/**
 * 应用模式：写 <html data-theme>，同步 color-scheme（滚动条、原生控件跟着变），
 * 再让 Tauri 把窗口外观也切过去 —— 标题栏按钮区、右键菜单、下拉框都由系统画，
 * 只改 CSS 的话会留下「内容是深色、窗口边框还是浅色」的割裂感。
 * `setTheme(null)` 是 Tauri 里「回到跟随系统」的表达方式。
 */
export function applyMode(mode: ThemeMode): void {
  const resolved = resolveMode(mode);
  const root = document.documentElement;
  root.dataset.theme = resolved;
  root.style.colorScheme = resolved;

  try {
    getCurrentWindow()
      .setTheme(mode === "auto" ? null : mode)
      .catch(() => {
        /* 权限未开或非 Tauri 环境：CSS 已经切了，原生外观跟随不到就算了 */
      });
  } catch {
    /* 浏览器预览环境没有 __TAURI__，忽略 */
  }
}

export function saveMode(mode: ThemeMode): void {
  try {
    window.localStorage.setItem(STORAGE_KEY, mode);
  } catch {
    /* 隐私模式写不进去，本次会话内仍然生效 */
  }
}

/**
 * 订阅系统明暗变化。只在 mode === "auto" 时重算，
 * 否则手动选的浅色会被系统切换悄悄改掉。
 */
export function watchSystemTheme(getMode: () => ThemeMode): () => void {
  let mq: MediaQueryList;
  try {
    mq = window.matchMedia("(prefers-color-scheme: dark)");
  } catch {
    return () => {};
  }
  const onChange = () => {
    if (getMode() === "auto") applyMode("auto");
  };
  mq.addEventListener("change", onChange);
  return () => mq.removeEventListener("change", onChange);
}

/** 组件里用的状态：读初值、切换时落盘并应用。 */
export function useThemeMode(): [ThemeMode, (mode: ThemeMode) => void] {
  const [mode, setMode] = useState<ThemeMode>(() => readMode());

  useEffect(() => {
    applyMode(mode);
    return watchSystemTheme(() => mode);
  }, [mode]);

  const change = useCallback((next: ThemeMode) => {
    setMode(next);
    saveMode(next);
    applyMode(next);
  }, []);

  return [mode, change];
}
