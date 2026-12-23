import { invoke } from "@tauri-apps/api/core";
import type {
  Account,
  AppConfig,
  CheckinItem,
  CheckinSummary,
  CreditItem,
  CurrentIdentity,
  CreditSummary,
  GrowthItem,
  GrowthSummary,
  LocalAiDetect,
  LocalAiLogTail,
  LocalAiStatus,
  ModelError,
  LogRecord,
  FerryLogTail,
  FerryStatus,
  FreeHubDailyCheck,
  FreeHubDiagnostics,
  FreeHubSelfcheck,
  FreeHubState,
  FreeHubTestResult,
  OrcaTermLoginStatus,
  OrcaTermState,
  DoubaoLoginStatus,
  DoubaoQuota,
  DoubaoState,
  AntigravityLoginStatus,
  AntigravityQuota,
  AntigravityState,
  LoomyLoginStart,
  LoomyLoginStatus,
  LoomyQuota,
  LoomyCheckin,
  LoomyCheckinResult,
  LoomyState,
  CroliState,
  CroliLoginStart,
  CroliLoginPoll,
  CroliCheckinResult,
  CroliModelsResult,
  CroliInjectResult,
  InjectConfig,
  InjectEntry,
  OAuthPoll,
  OAuthStart,
  PendingAccount,
  ProfileList,
  ProfileSaveResult,
  StorePaths,
  SwitchPreflight,
  ClientPathProbe,
  SwitchResult,
  SysMetrics,
  UsageSummary,
  WbaiAccount,
  WbaiCredits,
  WbaiUsage,
  WbaiCheckinResult,
  WbaiImportResult,
  WbaiLoginPoll,
  WbaiModels,
  WbaiProbeResult,
  WbaiStatus,
  WorkbuddyQuota,
  MaasActionResult,
  MaasLoginPoll,
  MaasState,
  MegaSeekActionResult,
  MegaSeekLoginPoll,
  MegaSeekState,
  UpdateInfo,
} from "./types";

export const listAccounts = () => invoke<Account[]>("list_accounts");

export const getConfig = () => invoke<AppConfig>("get_config");

export const setConfig = (
  autoEnabled: boolean,
  backupHour: number,
  backupMinute: number,
  autoGrowth?: boolean,
  freeModel?: string,
  // 客户端路径：留空字符串 = 恢复自动探测。不传则保持原值不动。
  clientAuthFile?: string,
  clientAppPath?: string,
) =>
  invoke<AppConfig>("set_config", {
    autoEnabled,
    backupHour,
    backupMinute,
    autoGrowth,
    freeModel,
    clientAuthFile,
    clientAppPath,
  });

export const getLogs = (limit = 80) => invoke<LogRecord[]>("get_logs", { limit });

/** 最近一次系统采样。由后端每秒刷新，前端轮询取用。 */
export const sysMetrics = () => invoke<SysMetrics>("sys_metrics");

/** 改菜单栏显示项，立即生效并写回配置。 */
export const setMenubarItems = (items: string[]) =>
  invoke<AppConfig>("set_menubar_items", { items });

export const getStorePaths = () => invoke<StorePaths>("store_paths");

export const checkinAll = () => invoke<CheckinSummary>("checkin_all");

export const checkinOne = (id: string) => invoke<CheckinItem>("checkin_one", { id });

export const deleteAccount = (id: string) => invoke<void>("delete_account", { id });

export const importLocalAccounts = () =>
  invoke<{
    ok: boolean;
    error?: string;
    source?: string;
    imported?: number;
    merged?: number;
  }>("import_local_accounts");

export const addAccount = (payload: {
  uid?: string;
  nickname?: string;
  accessToken: string;
  refreshToken?: string;
  domain?: string;
}) =>
  invoke<string>("add_account", {
    uid: payload.uid || null,
    nickname: payload.nickname || null,
    accessToken: payload.accessToken,
    refreshToken: payload.refreshToken || null,
    domain: payload.domain || null,
  });

// 独立授权登录：每个账号各走一次官方授权，不受客户端登录位限制。

export const oauthLoginStart = () => invoke<OAuthStart>("oauth_login_start");

export const oauthLoginOpen = (loginId: string) => invoke<void>("oauth_login_open", { loginId });

export const oauthLoginPoll = (loginId: string) => invoke<OAuthPoll>("oauth_login_poll", { loginId });

export const oauthLoginCancel = (loginId: string) => invoke<boolean>("oauth_login_cancel", { loginId });

// 积分查询：只读，不消耗积分、不影响签到。

export const fetchCreditsAll = () => invoke<CreditSummary>("fetch_credits_all");

export const fetchCreditsOne = (id: string) => invoke<CreditItem>("fetch_credits_one", { id });

// 账号切换：会覆写官方客户端登录态，restart 为真时还会重启客户端。

export const switchPreflight = () => invoke<SwitchPreflight>("switch_preflight");

/** 客户端路径探测：列出扫到的数据目录与登录态文件，界面上让用户点选。 */
export const probeClientPaths = () => invoke<ClientPathProbe>("probe_client_paths");

/**
 * 切换账号。
 *
 * `creditsOnly` 为真时只把登录态文件里的凭证换成目标账号的，登录身份与本地现场都不动
 * —— 客户端仍显示原来那个账号，但模型调用按目标账号的额度结算。
 *
 * `force` 为真时允许把签到侧独立持有的账号写进客户端。默认拒绝：写进去之后客户端刷新
 * 一次就会把 refresh token 轮换掉，该账号的自动签到随即失效。
 */
export const switchToAccount = (
  id: string,
  restart: boolean,
  keepSession: boolean,
  creditsOnly = false,
  force = false,
) => invoke<SwitchResult>("switch_to_account", { id, restart, keepSession, creditsOnly, force });

// 分层快照：一个账号一套现场，切换时成套换回去，会话才不会断。

export const profileList = () => invoke<ProfileList>("profile_list");

/** 保存"当前登录账号"的现场。客户端在跑时会先退出、存完再自动拉起。 */
export const profileSave = (autoClose = true) =>
  invoke<ProfileSaveResult>("profile_save", { autoClose });

export const profileDelete = (uid: string) => invoke<void>("profile_delete", { uid });

/** 谁在登录 / 谁在付费。用「只换额度」切过之后两者不同。 */
export const currentIdentity = () => invoke<CurrentIdentity>("current_identity");

// 成长中心：旅行 / 盲盒 / 任务领奖。三个动作各自独立容错。

export const growthRunOne = (id: string) => invoke<GrowthItem>("growth_run_one", { id });

export const growthRunAll = () => invoke<GrowthSummary>("growth_run_all");

/** 待体验任务（进度没达标的）。顺带把没接取的任务接取掉。 */
export const growthPending = () =>
  invoke<{ accounts: PendingAccount[] }>("growth_pending");

/** 用系统默认方式打开 deeplink / 站内地址。 */
export const openLink = (url: string) => invoke<void>("open_link", { url });

// 积分趋势：官方逐请求明细，本地按日汇总。

export const usageCached = () => invoke<UsageSummary>("usage_cached");

export const fetchUsageAll = () => invoke<UsageSummary>("fetch_usage_all");

// 国内版免费模型上限：撞限反推（只读本地日志样本 + 今日条数）。

export const workbuddyQuota = () => invoke<WorkbuddyQuota>("workbuddy_quota");

export const workbuddyQuotaScan = () =>
  invoke<{ hits: number }>("workbuddy_quota_scan");

// 本地 AI 监控：只读本机推理后端与日志，不改任何东西。功能默认关闭。

export const localAiStatus = () => invoke<LocalAiStatus>("local_ai_status");

export const localAiDetect = () => invoke<LocalAiDetect>("local_ai_detect");

export const localAiTail = (file: string, lines = 150) =>
  invoke<LocalAiLogTail>("local_ai_tail", { file, lines });

export const setLocalAiConfig = (enabled: boolean, logDir: string, smctempPath: string) =>
  invoke<AppConfig>("set_local_ai_config", { enabled, logDir, smctempPath });

/**
 * 把本地 llama.cpp 后端一键写进 WorkBuddy 的模型列表。
 * 只对 OpenAI 兼容且当前在跑的后端有效；后端没起会直接报错，不写死链。
 */
export const localAiInject = (port: number) =>
  invoke<{ ok: boolean; port: number; id: string; state: string; name: string }>(
    "local_ai_inject",
    { port },
  );

/** 摘掉本程序写进去的那条（用户手写的同款条目不在此列）。 */
export const localAiUninject = (port: number) =>
  invoke<{ ok: boolean; port: number; removed: number }>("local_ai_uninject", { port });

// 菜单栏面板：窗口显隐一律走后端，前端不直接持有窗口句柄（也就不需要窗口权限）。

export const popoverHide = () => invoke<void>("popover_hide");

export const popoverOpenMain = () => invoke<void>("popover_open_main");

/** 面板高度贴合内容：面板是固定宽度的独立窗口，高度得由前端量出来回传。 */
export const popoverResize = (height: number) => invoke<void>("popover_resize", { height });

export const quitApp = () => invoke<void>("quit_app");

// 模型摆渡：把 OpenCode 的免费模型摆渡给 WorkBuddy。
// 这是全应用唯一会开本地端口的模块，所以启停与所有管理动作都留在后端。

export const ferryStatus = () => invoke<FerryStatus>("ferry_status");

export const ferryStart = () => invoke<FerryStatus>("ferry_start");

export const ferryStop = () => invoke<FerryStatus>("ferry_stop");

export const ferryProbe = (model?: string) =>
  invoke<{ started?: boolean; probing?: number; reused?: number; message?: string }>("ferry_probe", {
    model: model ?? null,
  });

export const ferryRefresh = () => invoke<{ count?: number }>("ferry_refresh");

export const ferryImport = () => invoke<{ count?: number; changed?: boolean; error?: string }>("ferry_import");

export const ferrySelection = (model: string, selected: boolean) =>
  invoke<{ excludedModels: string[] }>("ferry_selection", { model, selected });

export const ferrySetProxy = (enabled: boolean) =>
  invoke<{ useSystemProxy: boolean }>("ferry_set_proxy", { enabled });

export const ferryLogs = (lines = 120) => invoke<FerryLogTail>("ferry_logs", { lines });

// 辅助功能驱动：界面自动化只用于「必须发生在客户端里」的动作。
// 授权归用户在系统设置里给，这里的命令只回报状态、触发一次授权提示、dump 界面树。

/** 辅助功能的状态：`windows > 0` 才是真读得到界面，`trusted` 只表示系统设置里勾没勾。 */
export type AxStatus = {
  trusted: boolean;
  /** 是否允许控制 WorkBuddy（仅部分 App 授权时为 true，但整机覆盖为 false）。 */
  targetTrusted?: boolean | null;
  /** 是否开启了整机覆盖（27.3 之前的授权按整机计）。 */
  fullOverride?: boolean | null;
  /** all=整机覆盖 / target=仅目标 App / partial=仅允许了其他 App / none=无。 */
  scope?: string | null;
  clientPid: number | null;
  windows: number;
  /** 平台标识：Windows 没有「辅助功能」授权这一步，界面据此隐藏授权入口。 */
  platform?: string;
};

export const axStatus = () => invoke<AxStatus>("ax_status");

export const axProbe = () =>
  invoke<{ path: string; lines: number; windows: number; head: string }>("ax_probe");

export const axRequestTrust = () => invoke<AxStatus>("ax_request_trust");

/** 启动授权引导里的一项系统权限。`ok` 为假就是要带用户去系统设置勾。 */
export type PermissionItem = {
  id: string;
  title: string;
  ok: boolean;
  detail: string;
  /** 该项在系统设置里的位置，直接展示给用户照着找。 */
  where: string;
  /** 按 macOS 版本给出的操作步骤（例如 27.3 起要手动「+」添加应用）。 */
  steps?: string[];
  /** 只授权了部分 App（控制 WorkBuddy 可以，但模拟按键需要整机覆盖）。 */
  partialAccess?: boolean;
};

/** 启动授权引导的清单。Windows 的 `items` 恒为空（没有这套系统授权）。 */
export type PermissionsStatus = {
  platform: string;
  items: PermissionItem[];
  /** macOS 版本号，用于引导框底部诊断行。 */
  osVersion?: string;
  /** 当前运行的 App 路径（判断是否从 dmg / 临时位置运行）。 */
  appPath?: string;
  /** 从磁盘映像或 App Translocation 临时目录运行：授权前应先拖进「应用程序」。 */
  transient?: boolean;
};

export const permissionsStatus = () => invoke<PermissionsStatus>("permissions_status");

/** 打开对应权限的系统设置面板。 */
export const permissionsOpen = (id: string) => invoke<void>("permissions_open", { id });

/** 清掉系统里旧的辅助功能授权记录并重启 App（旧 adhoc 版本残留的无效记录）。 */
export const permissionsResetAccessibility = () =>
  invoke<void>("permissions_reset_accessibility");

/**
 * 体验专家任务：完整跑一遍「打开专家页 → 召唤 → 说一句话 → 等回复 → 回查进度」。
 *
 * 链接里没有专家 id 的任务返回 `{ skipped: true }`，调用方据此退回「只打开链接」。
 * `completed` 是**服务端的判定**，不是「消息发出去了」—— 两者经常不一致，
 * 界面必须按 `completed` 说话。整个动作 10 秒起、最长约 2 分钟（等回复），
 * 期间会抢前台、动鼠标。
 */
export const axRunExpert = (
  jumpUrl: string,
  title: string,
  code: string,
  account: string | null,
) =>
  invoke<{
    skipped?: boolean;
    reason?: string;
    note?: string;
    model?: string | null;
    steps?: string[];
    completed?: boolean;
    waited?: number;
    progress?: { found: boolean; current: number; target: number; done: boolean; status: string };
  }>("ax_run_expert", { jumpUrl, title, code, account });

// ---------------------------------------------------------------------------
// 国际版摆渡
//
// 登录沿用与国内版同一套交互（申请 → 打开浏览器 → 轮询），后端命令前缀是 `wbai_`。
// ---------------------------------------------------------------------------

export const wbaiStatus = () => invoke<WbaiStatus>("wbai_status");

export const wbaiAccount = () => invoke<WbaiAccount>("wbai_account");

/** 国际版账号余额。全部账号一次查完，失败的在 items 里单独带 message。 */
export const wbaiCredits = () => invoke<WbaiCredits>("wbai_credits");

/** 最近 30 天用量：credit 与请求条数各一份，已按日合并。 */
export const wbaiUsage = () => invoke<WbaiUsage>("wbai_usage");

/** 立即给全部 workbuddyAI 账号签到（自动签到也走同一套逻辑）。 */
export const wbaiCheckin = () => invoke<WbaiCheckinResult>("wbai_checkin");

export const wbaiStart = () => invoke<WbaiStatus>("wbai_start");

export const wbaiStop = () => invoke<WbaiStatus>("wbai_stop");

export const wbaiLoginStart = () => invoke<OAuthStart>("wbai_login_start");

export const wbaiLoginOpen = (loginId: string) =>
  invoke<void>("wbai_login_open", { loginId });

export const wbaiLoginPoll = (loginId: string) =>
  invoke<WbaiLoginPoll>("wbai_login_poll", { loginId });

export const wbaiLoginCancel = (loginId: string) =>
  invoke<boolean>("wbai_login_cancel", { loginId });

export const wbaiLogout = () => invoke<WbaiAccount>("wbai_logout");

/** 切换当前账号。只影响之后的请求，不打断正在进行的流式回答。 */
export const wbaiSwitchAccount = (accountId: string) =>
  invoke<WbaiAccount>("wbai_switch_account", { accountId });

/** 从本机移除一个账号（移除当前账号时会自动切到下一个）。 */
export const wbaiRemoveAccount = (accountId: string) =>
  invoke<WbaiAccount>("wbai_remove_account", { accountId });

/** 自动路由开关：当前账号额度用尽时，自动换下一个账号重试这次请求。 */
export const wbaiAutoRoute = (enabled: boolean) =>
  invoke<{ autoRoute: boolean }>("wbai_auto_route", { enabled });

/** 模型目录 + 当前勾选 + 上次探测结论。目录在后端有 30 秒缓存，随取随用。 */
export const wbaiModels = () => invoke<WbaiModels>("wbai_models");

/** scope = "all" 测整个目录，否则只测已勾选的；force 忽略探测缓存。 */
export const wbaiProbe = (scope: "all" | "selected" = "selected", force = false) =>
  invoke<WbaiProbeResult>("wbai_probe", { scope, force });

export const wbaiSelection = (model: string, selected: boolean) =>
  invoke<{ ok: boolean; count: number }>("wbai_selection", { model, selected });

export const wbaiImport = () => invoke<WbaiImportResult>("wbai_import");

export const wbaiLogs = (lines = 120) => invoke<FerryLogTail>("wbai_logs", { lines });

// ---------------------------------------------------------------------------
// 自定义模型（免费渠道）—— 全部经 IPC 转到本机网关，前端不直接发 HTTP。
// ---------------------------------------------------------------------------

/** 渠道清单 + 网关状态。网关没起时返回 offline: true，不算错误。 */
export const freehubState = () => invoke<FreeHubState>("freehub_state");

/** patch 里只放要改的字段（apiKey / endpoint / proxy / note / models / disabled）。 */
export const freehubSave = (name: string, patch: Record<string, unknown>, create = false) =>
  invoke<{ ok: boolean; name: string; justActivated: boolean; queueSize: number }>(
    "freehub_save",
    { name, patch, create },
  );

export const freehubDelete = (name: string) =>
  invoke<{ ok: boolean }>("freehub_delete", { name });

export const freehubTier = (tier: string) =>
  invoke<{ ok: boolean; tier: string; queueSize: number }>("freehub_tier", { tier });

/** 真发一次请求量延迟；只回显结果，不写进网关记账。 */
export const freehubTest = (name: string, model?: string) =>
  invoke<FreeHubTestResult>("freehub_test", { name, model });

/** 拉起网关（macOS 走 launchctl kickstart）。 */
export const freehubStart = () => invoke<{ ok: boolean }>("freehub_start");

/** 一键诊断：网关版本 / 注入结果 / 三平台登录态 / 日志尾部。 */
export const freehubDiagnostics = () => invoke<FreeHubDiagnostics>("freehub_diagnostics");

/** 渠道自检：四个渠道各真发一次最小对话，逐条给结论（可能要等十几秒到两分钟）。 */
export const freehubSelfcheck = () => invoke<FreeHubSelfcheck>("freehub_selfcheck");

/** Any 里所有渠道的每日可用性自检：当天走缓存，force=true 才真发请求。 */
export const freehubDailyCheck = (force = false) =>
  invoke<FreeHubDailyCheck>("freehub_daily_check", { force });

/** 在系统浏览器打开「申请 key」页。与 openLink 分开：那条只放行 workbuddy 站内地址。 */
export const freehubOpen = (url: string) => invoke<void>("freehub_open", { url });

// ---------------------------------------------------------------------------
// OrcaTerm 免费模型 —— 全部经 IPC 转到本机网关，前端不碰 cookie、不发 HTTP。
// 登录：网关拉独立浏览器扫码 → 写 config.json → 热重载；这里只触发 + 轮询进度。
// ---------------------------------------------------------------------------

export const orcatermState = () => invoke<OrcaTermState>("orcaterm_state");

/** 把 7 个 OrcaTerm 模型写进 WorkBuddy（幂等；启动时已自动做过，这里供手动重试）。 */
export const orcatermInjectModels = () => invoke<string>("orcaterm_inject_models");

export const orcatermLogin = () => invoke<{ ok: boolean; already?: boolean; started?: boolean; message: string }>("orcaterm_login");

export const orcatermLoginStatus = () => invoke<OrcaTermLoginStatus>("orcaterm_login_status");

/** 多账号：切换启用中的账号（同一时间只生效一个）。 */
export const orcatermSetActive = (id: string) =>
  invoke<{ ok: boolean; activeId: string; credential: boolean }>("orcaterm_set_active", { id });

/** 多账号：移除一个账号，删的是启用中的那个时网关自动切到剩下的第一个。 */
export const orcatermRemoveAccount = (id: string) =>
  invoke<{ ok: boolean; activeId: string }>("orcaterm_remove_account", { id });

/** models 传数组或换行/逗号分隔的字符串都行（网关侧统一解析）。 */
export const orcatermSave = (
  models: string[] | string,
  injectSystem?: string,
  autoLock?: boolean,
) =>
  invoke<{ ok: boolean; models: string[]; injectSystem: string }>("orcaterm_save", {
    models,
    injectSystem: injectSystem ?? null,
    autoLock: autoLock ?? null,
  });

export const orcatermTest = (model?: string) =>
  invoke<FreeHubTestResult>("orcaterm_test", { model: model ?? null });

/** 网关没起时拉起（复用自定义模型那套 LaunchAgent）。 */
export const orcatermStart = () => invoke<{ ok: boolean }>("orcaterm_start");

// ---------------------------------------------------------------------------
// 豆包网页额度
// ---------------------------------------------------------------------------

export const doubaoState = () => invoke<DoubaoState>("doubao_state");

export const doubaoLogin = () => invoke<{ ok: boolean; started?: boolean; message: string }>("doubao_login");

export const doubaoLoginStatus = () => invoke<DoubaoLoginStatus>("doubao_login_status");

export const doubaoCheckin = (force = false) =>
  invoke<{
    ok: boolean;
    already?: boolean;
    message: string;
    days?: number;
  }>("doubao_checkin", { force });

export const doubaoSave = (models: string[] | string, autoCheckin?: boolean) =>
  invoke<{ ok: boolean; models: string[]; autoCheckin: boolean }>("doubao_save", {
    models,
    autoCheckin: autoCheckin ?? null,
  });

export const doubaoQuota = () => invoke<DoubaoQuota>("doubao_quota");

export const doubaoTest = (model?: string) =>
  invoke<FreeHubTestResult>("doubao_test", { model: model ?? null });

export const doubaoInjectModels = () => invoke<string>("doubao_inject_models");

// ---------------------------------------------------------------------------
// Antigravity（Google Cloud Code Assist）与注入开关
// ---------------------------------------------------------------------------

export const antigravityState = () => invoke<AntigravityState>("antigravity_state");

export const antigravityLogin = () =>
  invoke<{ ok: boolean; started?: boolean; message: string }>("antigravity_login");

export const antigravityLoginStatus = () =>
  invoke<AntigravityLoginStatus>("antigravity_login_status");

export const antigravityQuota = (force = false) =>
  invoke<AntigravityQuota>("antigravity_quota", { force });

export const antigravitySave = (models: string[] | string) =>
  invoke<{ ok: boolean; models: string[] }>("antigravity_save", { models });

export const antigravityTest = (model?: string) =>
  invoke<FreeHubTestResult>("antigravity_test", { model: model ?? null });

// ---------------------------------------------------------------------------
// Loomy（讯飞桌面 AI 助理）：网页登录（浏览器收短信）+ 多账号，登录态 14 天
// ---------------------------------------------------------------------------

export const loomyState = () => invoke<LoomyState>("loomy_state");

/** 打开本机登录页（浏览器里收短信验证码） */
export const loomyLogin = () => invoke<LoomyLoginStart>("loomy_login");

export const loomyLoginStatus = () => invoke<LoomyLoginStatus>("loomy_login_status");

/** 切换启用中的账号（同一时间只能启用一个） */
export const loomySetActive = (id: string) =>
  invoke<{ ok: boolean; activeId: string }>("loomy_set_active", { id });

export const loomyRemoveAccount = (id: string) =>
  invoke<{ ok: boolean; activeId: string }>("loomy_remove", { id });

export const loomyQuota = (force = false) =>
  invoke<LoomyQuota & { ok?: boolean }>("loomy_quota", { force });

/** 积分明细 + 今日签到态（workspace 域名，与模型网关共用同一份 session） */
export const loomyPoints = () =>
  invoke<{ ok: boolean; points?: LoomyQuota; checkin?: LoomyCheckin; error?: string }>("loomy_points");

/**
 * 每日签到。被讯飞风控要求人机验证时回 `needVerify: true` + `verifyUrl`，
 * 面板在浏览器里打开 verifyUrl，验证页自己把结果回传给网关。
 */
export const loomyCheckin = () =>
  invoke<LoomyCheckinResult>("loomy_checkin");

export const loomySetAutoCheckin = (enabled: boolean) =>
  invoke<{ ok: boolean; autoCheckin: boolean }>("loomy_set_auto_checkin", { enabled });

export const loomySave = (models: string[] | string) =>
  invoke<{ ok: boolean; models: string[] }>("loomy_save", { models });

export const loomyLogout = () => invoke<{ ok: boolean }>("loomy_logout");

export const loomyTest = (model?: string) =>
  invoke<FreeHubTestResult>("loomy_test", { model: model ?? null });

// ---------------------------------------------------------------------------
// Croli：网页登录（Clerk OAuth + 本机回环）、多账号、积分与每日签到
// ---------------------------------------------------------------------------

export const croliState = () => invoke<CroliState>("croli_state");

/** 申请一轮网页登录，返回浏览器该打开的地址 */
export const croliLoginStart = () => invoke<CroliLoginStart>("croli_login_start");

/** 打开登录页（只认本进程申请过的地址） */
export const croliLoginOpen = (loginId: string) =>
  invoke<void>("croli_login_open", { loginId });

/** 轮询一次：回调到达后主进程会用 code 换 token */
export const croliLoginPoll = (loginId: string) =>
  invoke<CroliLoginPoll>("croli_login_poll", { loginId });

export const croliLoginCancel = (loginId: string) =>
  invoke<boolean>("croli_login_cancel", { loginId });

export const croliSwitch = (id: string) => invoke<{ ok: boolean; activeId: string }>("croli_switch", { id });

export const croliRemove = (id: string) =>
  invoke<{ ok: boolean; activeId: string; left: number }>("croli_remove", { id });

/** 每日签到：主进程先取任务清单找到签到任务，再提交 */
export const croliCheckin = () => invoke<CroliCheckinResult>("croli_checkin");

/** 当前账号能用的模型（读上游网关的 /v1/models） */
export const croliModels = () => invoke<CroliModelsResult>("croli_models");

/** 把当前账号的模型写进 WorkBuddy 的 models.json */
export const croliInject = () => invoke<CroliInjectResult>("croli_inject");

/** 诊断：两条上游接口的原始回答 */
export const croliProbe = () => invoke<Record<string, unknown>>("croli_probe");

/** 最近报错：国际版摆渡 + 8901 网关两路合并，时间倒序。 */
export const errorsRecent = (limit = 30) =>
  invoke<{ errors: ModelError[] }>("errors_recent", { limit });

export const freehubInjectModels = () => invoke<string>("freehub_inject_models");

export const freehubInjectState = () => invoke<InjectConfig>("freehub_inject_state");

export const freehubSetInject = (
  provider: "orcaterm" | "doubao" | "antigravity" | "loomy" | "any",
  patch: { enabled?: boolean; rotate?: string[]; inject?: string[] },
) => invoke<{ ok: boolean; provider: string; inject: InjectEntry }>("freehub_set_inject", { provider, ...patch });

/** 蚂蚁数科 MaaS：多账号、当前账号、额度与邀请快照、模型清单（含倍率与是否已配置） */
export const maasState = () => invoke<MaasState>("maas_state");

/** 打开应用内登录窗口（控制台 Token Plan 页，未登录会自动跳蚂蚁云 SSO） */
export const maasLoginStart = () => invoke<{ started: boolean }>("maas_login_start");

/** 轮询登录窗口：userInfo 成功就保存账号并返回最新 state */
export const maasLoginPoll = () => invoke<MaasLoginPoll>("maas_login_poll");

export const maasLoginCancel = () => invoke<boolean>("maas_login_cancel");

/** 拉指定账号（缺省为当前账号）的额度总览 / 套餐包 / 邀请信息 / 模型清单 */
export const maasRefresh = (accountId?: string) =>
  invoke<MaasState>("maas_refresh", { accountId: accountId ?? null });

export const maasSwitch = (accountId: string) =>
  invoke<MaasState>("maas_switch", { accountId });

export const maasRemove = (accountId: string) =>
  invoke<MaasState>("maas_remove", { accountId });

/** 保存（或传空串清除）某个账号的 API Key：和登录 cookie 存在同一个账号记录里 */
export const maasSetApiKey = (accountId: string, apiKey: string) =>
  invoke<MaasActionResult>("maas_set_api_key", { accountId, apiKey });

/** 点某个模型：配置到 / 移出 WorkBuddy 的模型列表（用当前账号保存的 API Key） */
export const maasConfigModel = (modelId: string, enabled: boolean) =>
  invoke<MaasActionResult>("maas_config_model", { modelId, enabled });

/** 一键把清单里的全部对话模型配置到 WorkBuddy */
export const maasConfigAll = () => invoke<MaasActionResult>("maas_config_all");

// ---------------------------------------------------------------------------
// MegaSeek（megaseek.dev）：每日 100M Token 免费额度
// ---------------------------------------------------------------------------

/** 本地账号列表、当前账号、固定模型（deepseek-v4.1-flash）及是否已配置 */
export const megaseekState = () => invoke<MegaSeekState>("megaseek_state");

/** 打开应用内登录窗口（megaseek.dev/login，需在窗口里完成邮箱登录与人机验证） */
export const megaseekLoginStart = () => invoke<{ started: boolean }>("megaseek_login_start");

/** 轮询登录窗口：拿到 ms_session 且 /api/customer/me 可读就保存账号并返回最新 state */
export const megaseekLoginPoll = () => invoke<MegaSeekLoginPoll>("megaseek_login_poll");

export const megaseekLoginCancel = () => invoke<boolean>("megaseek_login_cancel");

/** 拉指定账号（缺省为当前账号）的额度 / 用量 / Key 列表 */
export const megaseekRefresh = (accountId?: string) =>
  invoke<MegaSeekState>("megaseek_refresh", { accountId: accountId ?? null });

export const megaseekSwitch = (accountId: string) =>
  invoke<MegaSeekState>("megaseek_switch", { accountId });

export const megaseekRemove = (accountId: string) =>
  invoke<MegaSeekState>("megaseek_remove", { accountId });

/** 保存（或传空串清除）某个账号的 API Key：与登录 cookie 存在同一个 0600 账号文件里 */
export const megaseekSetApiKey = (accountId: string, apiKey: string) =>
  invoke<MegaSeekActionResult>("megaseek_set_api_key", { accountId, apiKey });

/** 在服务端创建该账号唯一的 API Key（明文只返回一次，立刻存本机；已有 Key 时拒绝） */
export const megaseekCreateKey = (accountId: string) =>
  invoke<MegaSeekActionResult>("megaseek_create_key", { accountId });

/** 用 GET /v1/models 校验已保存的 API Key 是否有效（不消耗 Token） */
export const megaseekTestKey = (accountId: string) =>
  invoke<MegaSeekActionResult>("megaseek_test_key", { accountId });

/** 配置 / 移除 deepseek-v4.1-flash 到 WorkBuddy 模型列表 */
export const megaseekConfigModel = (modelId: string, enabled: boolean) =>
  invoke<MegaSeekActionResult>("megaseek_config_model", { modelId, enabled });

// ---------------------------------------------------------------------------
// 软件内更新
// ---------------------------------------------------------------------------

/** 当前应用版本 */
export const updateAppVersion = () => invoke<string>("update_app_version");

/** 检查 GitHub Release 上的 latest.json：无新版本时 available 为 false */
export const updateCheck = () => invoke<UpdateInfo>("update_check");

/** 下载并安装更新，成功后命令内部重启应用 */
export const updateInstall = () => invoke<void>("update_install");
