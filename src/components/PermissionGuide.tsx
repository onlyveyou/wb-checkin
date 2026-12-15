import { useCallback, useEffect, useState } from "react";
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

  const items = status?.items ?? [];
  const missing = items.filter((item) => !item.ok);
  const allOk = items.length > 0 && missing.length === 0;

  return (
    <div className="mask">
      <div className="modal perm-guide">
        <div className="modal-head">使用前先授权</div>

        <div className="modal-body">
          <div className="hint">
            {allOk
              ? "两项都授权好了，可以开始使用。"
              : `还差 ${missing.length} 项。授权只能在系统设置里完成 —— 点「去授权」打开对应页面，勾上之后切回来，这里会自动变成已授权；如果开关已经打开但仍显示未授权，按 ⌘Q 退出本应用再打开即可。`}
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

          {error && <div className="note danger">{error}</div>}
        </div>

        <div className="modal-foot">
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
