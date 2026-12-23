import { useCallback, useEffect, useRef, useState } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import * as api from "../api";
import type { PermissionsStatus } from "../api";

interface Props {
  onClose: () => void;
}

/**
 * 启动授权引导：装好后第一次打开就把要用的系统权限列清。
 *
 * macOS 的「辅助功能」「App 管理」只能用户自己去系统设置里勾，以前藏在设置页
 * 角落，要等某个功能报错才发现。这里把状态、说明、入口一次摆出来：点「去授权」
 * 打开对应设置面板，切回来时轮询与窗口聚焦会把状态刷成已授权。
 */
export default function PermissionGuide({ onClose }: Props) {
  const [status, setStatus] = useState<PermissionsStatus | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let alive = true;
    const tick = () => {
      api
        .permissionsStatus()
        .then((next) => {
          if (alive) setStatus(next);
        })
        .catch(() => undefined);
    };
    tick();
    // 用户在系统设置里勾完切回来，多半就停在弹框上等结果：1.5 秒一轮足够快，
    // 又不会为了探测反复写删探针文件显得吵。
    const timer = window.setInterval(tick, 1500);
    let stop: (() => void) | undefined;
    getCurrentWindow()
      .onFocusChanged(({ payload }) => {
        if (payload) tick();
      })
      .then((unlisten) => {
        if (alive) stop = unlisten;
        else unlisten();
      })
      .catch(() => undefined);
    return () => {
      alive = false;
      window.clearInterval(timer);
      stop?.();
    };
  }, []);

  const grant = useCallback(async (id: string) => {
    setBusy(id);
    setError(null);
    try {
      await api.permissionsOpen(id);
    } catch (cause) {
      setError(String(cause));
    } finally {
      setBusy(null);
    }
  }, []);

  const resetAccessibility = useCallback(async () => {
    setBusy("reset");
    setError(null);
    try {
      // 成功后后端会直接重启应用，这里只处理失败回显
      await api.permissionsResetAccessibility();
    } catch (cause) {
      setError(String(cause));
      setBusy(null);
    }
  }, []);

  /** 列表曾经有缺项（这次引导是真的要授权），全部变绿后才自动关闭。 */
  const wasIncompleteRef = useRef(false);
  const closedRef = useRef(false);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  // 用户切回本窗口时，轮询/聚焦刷新会把最后一项刷成已授权；
  // 停留片刻让人看到「已授权」，然后自动收起引导框，不再需要手动点关闭。
  useEffect(() => {
    if (!status) return;
    const list = status.items ?? [];
    if (list.length === 0) return;
    if (list.some((item) => !item.ok)) {
      wasIncompleteRef.current = true;
      return;
    }
    if (!wasIncompleteRef.current || closedRef.current) return;
    const timer = window.setTimeout(() => {
      if (closedRef.current) return;
      closedRef.current = true;
      onCloseRef.current();
    }, 900);
    return () => window.clearTimeout(timer);
  }, [status]);

  const items = status?.items ?? [];
  const missing = items.filter((item) => !item.ok);
  const allOk = items.length > 0 && missing.length === 0;
  const canReset = missing.some((item) => item.id === "accessibility");
  const hasSteps = items.some((item) => (item.steps?.length ?? 0) > 0);

  return (
    <div className="mask">
      <div className="modal perm-guide">
        <div className="modal-head">使用前先授权</div>

        <div className="modal-body">
          <div className="hint">
            {allOk
              ? "两项都授权好了，可以开始使用。"
              : hasSteps
                ? `还差 ${missing.length} 项。照下面的步骤在系统设置里完成，切回本窗口后状态会自动刷新，全部授权后本提示会自动关闭。`
                : `还差 ${missing.length} 项。授权只能在系统设置里完成 —— 点「去授权」打开对应页面，勾上之后切回来，这里会自动变成已授权。如果开关已经打开但仍显示未授权：先按 ⌘Q 退出本应用再打开；还是不行就点下面「重置授权并重启」，再重新勾一次。`}
          </div>

          {status === null ? (
            <div className="hint">正在检查授权状态…</div>
          ) : (
            items.map((item) => (
              <div className="perm-row" key={item.id}>
                <div className="perm-body">
                  <div className="perm-title">
                    <span className={`check-mark${item.ok ? " ok" : " bad"}`}>
                      {item.ok ? "✓" : "!"}
                    </span>
                    <span className="perm-name">{item.title}</span>
                    <span className={`pill ${item.ok ? "ok" : "warn"}`}>
                      {item.ok ? "已授权" : "未授权"}
                    </span>
                  </div>
                  <div className="perm-desc">{item.detail}</div>
                  {!item.ok && <div className="perm-where">{item.where}</div>}
                  {!item.ok && item.steps && item.steps.length > 0 && (
                    <ol className="perm-steps">
                      {item.steps.map((step, index) => (
                        <li key={index}>{step}</li>
                      ))}
                    </ol>
                  )}
                  {!item.ok && item.partialAccess && (
                    <div className="perm-partial">
                      只选了「选取 App」还不够：读界面可以，但模拟按键会被系统丢弃。点该项右侧的 ⓘ 打开「控制整台 Mac 和所有 App」，或重新用「覆盖系统保护」授权。
                    </div>
                  )}
                </div>
                <button
                  className={`btn sm${item.ok ? " ghost" : " primary"}`}
                  disabled={item.ok || busy !== null}
                  onClick={() => grant(item.id)}
                >
                  {busy === item.id ? "打开中" : item.ok ? "已授权" : "去授权"}
                </button>
              </div>
            ))
          )}

          {status && status.platform === "macos" && (
            <div className="perm-diag">
              <div>
                macOS {status.osVersion || "?"}
                {status.appPath ? ` · ${status.appPath}` : ""}
              </div>
              {status.transient && (
                <div className="note danger">
                  当前是从磁盘映像或临时位置运行的。请先把 WB-Checkin 拖进「应用程序」再授权，否则系统登记的位置对不上。
                </div>
              )}
            </div>
          )}

          {error && <div className="note danger">{error}</div>}
        </div>

        <div className="modal-foot">
          {canReset && (
            <button
              className="btn ghost sm"
              onClick={resetAccessibility}
              disabled={busy !== null}
              title="删除系统里旧的授权记录并重启本应用，之后重新在系统设置里勾选一次"
            >
              {busy === "reset" ? "重置中" : "重置授权并重启"}
            </button>
          )}
          {allOk ? (
            <button className="btn primary" onClick={onClose} disabled={busy !== null}>
              开始使用
            </button>
          ) : (
            <button className="btn ghost" onClick={onClose} disabled={busy !== null}>
              稍后再说
            </button>
          )}
        </div>
      </div>
    </div>
  );
}
