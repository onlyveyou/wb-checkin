import { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import * as api from "../api";
import type { UpdateInfo, UpdateProgress } from "../types";

interface Props {
  currentVersion: string;
  /** 启动时静默检查的结果；打开弹层时直接复用，不再重复请求。 */
  initialInfo: UpdateInfo | null;
  onInfo: (info: UpdateInfo) => void;
  onClose: () => void;
}

type Phase = "checking" | "latest" | "available" | "downloading" | "installing" | "error";

function formatMB(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) {
    return "0 MB";
  }
  const mb = bytes / 1024 / 1024;
  return mb >= 100 ? `${mb.toFixed(0)} MB` : `${mb.toFixed(1)} MB`;
}

export default function UpdateDialog({ currentVersion, initialInfo, onInfo, onClose }: Props) {
  const [phase, setPhase] = useState<Phase>(() =>
    initialInfo ? (initialInfo.available ? "available" : "latest") : "checking",
  );
  const [info, setInfo] = useState<UpdateInfo | null>(initialInfo);
  const [error, setError] = useState<string | null>(null);
  const [showNotes, setShowNotes] = useState(false);
  const [progress, setProgress] = useState<{ downloaded: number; total: number }>({
    downloaded: 0,
    total: 0,
  });
  const busyRef = useRef(false);
  const aliveRef = useRef(true);

  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
    };
  }, []);

  const runCheck = async () => {
    setPhase("checking");
    setError(null);
    try {
      const next = await api.updateCheck();
      if (!aliveRef.current) {
        return;
      }
      setInfo(next);
      onInfo(next);
      setPhase(next.available ? "available" : "latest");
    } catch (cause) {
      if (!aliveRef.current) {
        return;
      }
      setError(String(cause));
      setPhase("error");
    }
  };

  useEffect(() => {
    if (!initialInfo) {
      void runCheck();
    }
    // 只在首次打开时自动检查一次；之后由用户点「重新检查」触发。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const startInstall = async () => {
    if (busyRef.current) {
      return;
    }
    busyRef.current = true;
    setError(null);
    setProgress({ downloaded: 0, total: 0 });
    setShowNotes(false);
    setPhase("downloading");

    let offProgress: (() => void) | undefined;
    let offInstalling: (() => void) | undefined;
    try {
      // 先挂监听再触发下载，避免第一段进度事件丢失。
      offProgress = await listen<UpdateProgress>("update://progress", (event) => {
        setProgress({
          downloaded: event.payload.downloaded,
          total: event.payload.total ?? 0,
        });
      });
      offInstalling = await listen("update://installing", () => setPhase("installing"));
      await api.updateInstall();
      // 安装成功后进程会重启；走到这里说明命令没有触发重启，按失败提示处理。
      if (aliveRef.current) {
        busyRef.current = false;
        setError("安装未完成：应用没有自动重启，请手动退出后重新打开");
        setPhase("error");
      }
    } catch (cause) {
      if (aliveRef.current) {
        busyRef.current = false;
        setError(String(cause));
        setPhase("error");
      }
    } finally {
      offProgress?.();
      offInstalling?.();
    }
  };

  const busy = phase === "downloading" || phase === "installing";
  const requestClose = () => {
    if (!busy) {
      onClose();
    }
  };

  const version = info?.version ?? "";
  const percent =
    progress.total > 0
      ? Math.min(100, Math.floor((progress.downloaded * 100) / progress.total))
      : 0;
  const notes = info?.notes?.trim() ?? "";

  const title =
    phase === "available"
      ? "发现新版本"
      : phase === "downloading" || phase === "installing"
        ? "下载更新"
        : phase === "checking"
          ? "检查更新"
          : "软件更新";

  return (
    <div className="mask" onClick={requestClose}>
      <div
        className="modal update-modal"
        role="dialog"
        aria-modal="true"
        aria-label="软件更新"
        onClick={(event) => event.stopPropagation()}
      >
        <div className="update-head">
          <h3>{title}</h3>
          <button
            className="update-min"
            onClick={requestClose}
            disabled={busy}
            aria-label="关闭"
            title={busy ? "下载中，请等待完成" : "关闭"}
          >
            –
          </button>
        </div>

        {phase === "checking" && (
          <div className="update-status">
            <span className="update-spinner" />
            <span>正在检查更新…</span>
          </div>
        )}

        {phase === "latest" && (
          <>
            <div className="update-lead">当前已是最新版本</div>
            <div className="update-sub">WB-Checkin v{currentVersion || info?.currentVersion || ""}</div>
            <div className="update-foot">
              <button className="btn ghost sm" onClick={() => void runCheck()}>
                重新检查
              </button>
              <button className="btn primary sm" onClick={onClose}>
                关闭
              </button>
            </div>
          </>
        )}

        {phase === "error" && (
          <>
            <div className="update-error">{error ?? "检查更新失败"}</div>
            <div className="update-foot">
              <button className="btn ghost sm" onClick={onClose}>
                关闭
              </button>
              <button className="btn primary sm" onClick={() => void runCheck()}>
                重试
              </button>
            </div>
          </>
        )}

        {(phase === "available" || phase === "downloading" || phase === "installing") && (
          <>
            <div className="update-lead">
              {phase === "available" ? (
                <>
                  WB-Checkin <strong>v{version}</strong> 可用
                </>
              ) : phase === "downloading" ? (
                <>
                  WB-Checkin v{version} 正在下载
                </>
              ) : (
                <>
                  WB-Checkin v{version} 正在安装
                </>
              )}
            </div>
            {phase === "available" && (
              <div className="update-sub">当前版本 v{currentVersion || info?.currentVersion || ""}</div>
            )}

            {notes && phase !== "installing" && (
              <>
                <button
                  className="update-notes-toggle"
                  onClick={() => setShowNotes((open) => !open)}
                  aria-expanded={showNotes}
                >
                  发行说明
                  <span className={`update-chev${showNotes ? " open" : ""}`}>›</span>
                </button>
                {showNotes && <div className="update-notes">{notes}</div>}
              </>
            )}

            {phase === "downloading" && (
              <>
                <div className={`update-bar${progress.total > 0 ? "" : " indeterminate"}`}>
                  <div
                    className="update-bar-fill"
                    style={progress.total > 0 ? { width: `${percent}%` } : undefined}
                  />
                </div>
                <div className="update-progress-text">
                  {progress.total > 0
                    ? `下载中… ${percent}% · ${formatMB(progress.downloaded)} / ${formatMB(progress.total)}`
                    : `下载中… 已下载 ${formatMB(progress.downloaded)}`}
                </div>
              </>
            )}

            {phase === "installing" && (
              <>
                <div className="update-bar">
                  <div className="update-bar-fill" style={{ width: "100%" }} />
                </div>
                <div className="update-progress-text">正在替换应用并重启…</div>
              </>
            )}

            {phase === "available" && (
              <div className="update-foot">
                <button className="btn ghost sm" onClick={onClose}>
                  稍后
                </button>
                <button className="btn primary sm" onClick={() => void startInstall()}>
                  立即更新
                </button>
              </div>
            )}
          </>
        )}
      </div>
    </div>
  );
}
