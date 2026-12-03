import "./mock-ipc";
import React from "react";
import ReactDOM from "react-dom/client";
import App from "../src/App";
import PopoverApp from "../src/PopoverApp";
import "../src/styles.css";
// 预览与真机共用同一套主题层，否则预览看到的还是旧外观
import "../src/theme-apple.css";
import { applyMode, readMode, saveMode } from "../src/theme";

// ?theme=light|dark|auto 让同一份预览能截出两种外观，便于对照检查
const themeParam = new URLSearchParams(window.location.search).get("theme");
if (themeParam === "light" || themeParam === "dark" || themeParam === "auto") {
  saveMode(themeParam);
}

applyMode(readMode());


const previewParams = new URLSearchParams(window.location.search);

// 菜单栏面板预览：真实环境里它是 352×560 的独立透明窗口，
// 这里用同样尺寸套一层底色，才能看出圆角与外描边的观感。
// 截图核对时关掉过渡：headless 的虚拟时间不推进 CSS 过渡，
// 会拍到「背景停在旧状态」的假象（真实运行没问题）。
if (previewParams.get("noanim") === "1") {
  const style = document.createElement("style");
  style.textContent = "*,*::before,*::after{transition:none !important;animation:none !important}";
  document.head.appendChild(style);
}

const isPopoverPreview = previewParams.get("pop") === "1";

// ?tab=N 打开指定侧栏项，方便逐个面板截图核对（0=workbuddy, 1=本地 AI, 2=openCode…）
// 必须放在 previewParams 声明之后：模块顶层引用未初始化的 const 会直接抛错。
const tabParam = previewParams.get("tab");
if (tabParam) {
  const pick = () => {
    const items = document.querySelectorAll<HTMLButtonElement>(".nav-item");
    items[Number(tabParam)]?.click();
  };
  setTimeout(pick, 200);
  setTimeout(pick, 900);
}

if (isPopoverPreview) {
  document.body.style.background = "#e9e6e0";
  const root = document.getElementById("root") as HTMLElement;
  // 高度不写死：真实面板就是随内容变高的，预览跟着内容走才对得上
  root.style.cssText =
    "width:352px;margin:32px auto;border-radius:14px;" +
    "overflow:hidden;box-shadow:0 12px 32px rgba(0,0,0,.20);";

  // 面板是「常驻窗口 + 后端在弹出时发信号触发刷新」，浏览器里没有那条事件通道，
  // 这里补发一次 popover-shown，让预览的行为与真机（点图标弹出）一致 ——
  // 否则预览里面板永远停在「没被打开过」的状态，轮询也不会跑。
  //
  // 两个坑：一是这段必须留在 popover 分支里（放错分支就等于没执行）；
  // 二是重试不能用 rAF —— 一帧 ~16ms，40 帧窗口只有 0.6 秒，首屏渲染稍慢
  // 就把重试次数烧完，抢在监听器注册之前放弃了。
  let tries = 100;
  const announce = () => {
    if (window.__previewEmit?.("popover-shown")) return;
    if (--tries > 0) window.setTimeout(announce, 50);
  };
  window.setTimeout(announce, 50);
} else if (previewParams.get("bare") !== "1") {
  // ?bare=1 关掉这条提示，用于截 README / 文档配图（否则横幅会跟着进图）。
  const banner = document.createElement("div");
  banner.textContent = "浏览器预览模式 · 数据为演示内容，所有操作均不会真正执行";
  banner.style.cssText =
    "position:sticky;top:0;z-index:99;background:#fbf1dd;color:#96690f;" +
    "font:12px -apple-system,BlinkMacSystemFont,'PingFang SC',sans-serif;" +
    "padding:7px 20px;text-align:center;";
  document.body.prepend(banner);

}

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>{isPopoverPreview ? <PopoverApp /> : <App />}</React.StrictMode>,
);
