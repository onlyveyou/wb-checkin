export interface Account {
  id: string;
  uid: string | null;
  nickname: string | null;
  email: string | null;
  domain: string;
  hasRefreshToken: boolean;
  /** token 链的持有方：`checkin` = 签到侧独立授权，写进客户端会消耗掉签到链。 */
  tokenOwner: "checkin" | "client";
  needsRelogin: boolean;
  needsReloginReason: string | null;
  expiresAt: number | null;
  refreshExpiresAt: number | null;
  lastCheckinDate: string | null;
  lastCheckinResult: "ok" | "already" | "error" | null;
  lastCheckinMessage: string | null;
  lastCheckinAt: number | null;
  createdAt: number | null;
}

/** 本地 AI 监控：被监控的服务定义（与后端配置一一对应）。 */
export interface LocalAiServiceConfig {
  key: string;
  port: number;
  name: string;
  desc: string;
  /** 探活方式：gateway 只验端口 / llama 走 llama.cpp 接口 / comfyui 走 ComfyUI 接口。 */
  kind?: LocalAiKind;
  tcp_only: boolean;
}

/** 本地 AI 监控的开关与路径。路径留空表示使用约定位置。 */
export interface LocalAiConfig {
  enabled: boolean;
  log_dir: string;
  smctemp_path: string;
  services: LocalAiServiceConfig[];
}

export interface AppConfig {
  auto_enabled: boolean;
  backup_hour: number;
  backup_minute: number;
  /** 自动签到之后顺手处理成长中心（旅行 + 任务领奖，不含盲盒）。 */
  auto_growth: boolean;
  local_ai: LocalAiConfig;
  /** 菜单栏要显示的指标：net / disk / cpu / mem，空数组表示只留图标。 */
  menubar_items: string[];
  /** 界面自动化新建会话前先切到的模型，空字符串表示不切。 */
  free_model: string;
  /** 官方客户端登录态文件路径。留空 = 自动探测。 */
  client_auth_file: string;
  /** 客户端程序路径（macOS 是 .app，Windows 是 .exe）。留空 = 自动探测。 */
  client_app_path: string;
}

/** 系统指标。网速与 CPU 需要两次采样求差，启动后约一秒内为 null。 */
export interface SysMetrics {
  diskPercent: number | null;
  diskTotal: number | null;
  diskUsed: number | null;
  swapPercent: number | null;
  swapTotal: number | null;
  swapUsed: number | null;
  netDown: number | null;
  netUp: number | null;
  cpuPercent: number | null;
  memPercent: number | null;
  items: string[];
}

export interface CheckinItem {
  id: string;
  label: string;
  ok: boolean;
  result: "ok" | "already" | "error";
  message: string;
}

export interface CheckinSummary {
  total: number;
  succeeded: number;
  failed: number;
  items: CheckinItem[];
  finishedAt: number;
  skipped?: boolean;
}

export interface LogRecord {
  ts: number;
  date: string;
  accountId: string;
  account: string;
  /** growth 是自动成长中心（旅行/任务）的独立记录，不参与签到成功数统计。 */
  result: "ok" | "already" | "error" | "growth";
  message: string;
}

export interface StorePaths {
  dataDir: string;
  accounts: string;
  logs: string;
  config: string;
}

/** 独立授权登录：一次会话的开始。 */
export interface OAuthStart {
  loginId: string;
  authUrl: string;
  expiresIn: number;
}

/** 独立授权登录：轮询一次的结果。 */
export interface OAuthPoll {
  done: boolean;
  status: "pending" | "ok" | "error";
  account?: Account | null;
  error?: string | null;
  notice?: string | null;
  expiresIn: number;
}

/** 单个积分包的余额。`expiresAt` 是周期结束时间，形如 `2026-10-16 13:20:45`。 */
export interface CreditPackage {
  code: string;
  name: string;
  total: number;
  remain: number;
  used: number;
  unit: string;
  expiresAt: string;
}

/** 一个账号的积分查询结果。失败时只有 `ok` 与 `message`。 */
export interface CreditItem {
  id: string;
  label: string;
  ok: boolean;
  message?: string;
  total?: number;
  remain?: number;
  used?: number;
  unit?: string;
  nearestExpiry?: string | null;
  packages?: CreditPackage[];
  /** 当前套餐名（如「体验版」「专业版」），来自 summary 的 SubscriptionPackageName。 */
  planName?: string | null;
  /** 付费套餐商品码；免费/体验版为空。 */
  planCode?: string | null;
  /** 是否付费用户（summary 的 IsPaidUser）。 */
  planPaid?: boolean;
  /** 付费套餐周期结束时间；仅付费且有对应 paid-packages 条目时有值。 */
  planExpiresAt?: string | null;
  /** 是否自动续费；未知为 null。 */
  planAutoRenew?: boolean | null;
}

export interface CreditSummary {
  total: number;
  items: CreditItem[];
  finishedAt: number;
}

/** 账号切换前的环境检查结果。 */
/** 客户端路径自动探测的结果（设置页「自动探测」按钮用）。 */
export interface ClientPathProbe {
  /** 扫描起点：macOS 是 Application Support，Windows 是 %APPDATA%。 */
  base: string;
  /** 扫到的、看起来像客户端数据目录的路径。 */
  dataRoots: string[];
  /** 扫到的登录态文件（主文件在前，备份按时间倒序在后）。 */
  authFiles: string[];
  /** 当前生效的登录态路径。 */
  effective: string;
  effectiveExists: boolean;
}

export interface SwitchPreflight {
  authFilePath: string;
  authFileExists: boolean;
  authFileWritable: boolean;
  clientAppPath: string | null;
  clientInstalled: boolean;
  clientRunning: boolean;
  backupDir: string;
}

/** 账号切换的执行结果。 */
export interface SwitchResult {
  ok: boolean;
  account: string;
  authFilePath: string;
  backup: string | null;
  refreshed: boolean;
  refreshError: string | null;
  restarted: boolean;
  launchError: string | null;
  /** 是否走了分层快照（保留会话）。 */
  keptSession: boolean;
  /** 是否只换了凭证（登录身份未变）。 */
  creditsOnly: boolean;
  /** 切换前为原账号存的现场；未存档时为 null。 */
  savedProfile: ProfileSnapshot | null;
  saveError: string | null;
  /** 目标账号的恢复结果。`restored` 为 false 时 `reason` 说明原因。 */
  profileRestore: {
    restored: boolean;
    layers?: string[];
    savedAt?: number | null;
    reason?: string;
  } | null;
}

/** 谁在登录 / 谁在付费。用「只换额度」切过之后两者会不同。 */
export interface CurrentIdentity {
  loginUid: string | null;
  /** accessToken 的 JWT sub —— 真正扣积分的账号。 */
  billingUid: string | null;
  billingName: string | null;
}

/** 一份账号现场快照。 */
export interface ProfileSnapshot {
  uid: string;
  label: string | null;
  savedAt: number | null;
  sessionBytes: number;
  layers: string[];
}

export interface ProfileList {
  root: string;
  items: ProfileSnapshot[];
}

/** 保存现场的结果：比快照元信息多一个「是否顺手重启过客户端」。 */
export interface ProfileSaveResult extends ProfileSnapshot {
  restarted: boolean;
}

/** 成长中心单个动作的结果。 */
export interface GrowthAction {
  state: "ok" | "skip" | "fail" | "auth";
  message: string;
}

export interface GrowthItem {
  id: string;
  label: string;
  ok: boolean;
  message: string;
  travel: GrowthAction | null;
  lottery: GrowthAction | null;
  tasks: GrowthAction | null;
}

export interface GrowthSummary {
  total: number;
  succeeded: number;
  failed: number;
  items: GrowthItem[];
  finishedAt: number;
}

/** 一条待体验任务：进度没达标、也还没领奖。 */
export interface PendingTask {
  code: string;
  title: string;
  description: string;
  jumpUrl: string;
  reward: number;
  current: number;
  target: number;
}

export interface PendingAccount {
  id: string | null;
  label: string;
  ok: boolean;
  message: string | null;
  tasks: PendingTask[];
}

/** 一天的积分消耗。 */
export interface UsageDay {
  date: string;
  credit: number;
}

export interface UsageAccount {
  id: string;
  label: string;
  ok: boolean;
  message?: string | null;
  today: number;
  week: number;
  month: number;
  requests: number;
  days: UsageDay[];
}

export interface UsageSummary {
  accounts: UsageAccount[];
  /** 所有账号按日汇总后的序列。 */
  days: UsageDay[];
  finishedAt?: number;
  cached?: boolean;
}

/** 国内版免费模型（限流降级行里的 freeId）：今日已用条数 + 撞限反推上限。 */
export interface WorkbuddyFreeModel {
  id: string;
  name: string;
  /** 今天该模型的请求条数；用量接口失败时为 null。 */
  usedToday: number | null;
  observed?: WbaiObservedQuota | null;
}

export interface WorkbuddyQuota {
  ok: boolean;
  message?: string | null;
  /** 样本来自客户端当前登录的国内账号。 */
  account?: string | null;
  models: WorkbuddyFreeModel[];
  /** 今日条数查询失败的原因（不影响上限样本展示）。 */
  usageError?: string | null;
}

// ---------------------------------------------------------------------------
// 本地 AI 监控
// ---------------------------------------------------------------------------

/**
 * 服务状态三态。
 * - `ready` 运行中
 * - `cold` 网关空闲（按需启停，属正常状态，不是故障）
 * - `down` 端口在听但接口不响应，或端口未监听
 */
export type LocalAiState = "ready" | "cold" | "down";

/** 探测方式。决定读哪套接口，也决定界面上打什么标签。 */
export type LocalAiKind = "gateway" | "llama" | "comfyui";

/** ComfyUI 的补充信息（来自 `/system_stats` 与 `/queue`）。llama 服务为 null。 */
export interface LocalAiServiceMeta {
  /** ComfyUI 版本，如 0.3.45。 */
  version?: string;
  /** 第一个计算设备的名字，如 `mps` / `cuda:0 NVIDIA GeForce RTX 4090`。 */
  device?: string;
  /** 显存总量 / 剩余，单位字节。读不到时缺省。 */
  vramTotal?: number;
  vramFree?: number;
  /** 正在执行的任务数。 */
  queueRunning?: number;
  /** 排队中的任务数。 */
  queuePending?: number;
  /** 正在执行的 prompt id 前 8 位。 */
  current?: string;
}

/** 正在处理的一个推理任务（来自 llama.cpp 的 /slots）。 */
export interface LocalAiTask {
  task: number | null;
  promptTokens: number | null;
  processed: number | null;
  cache: number | null;
  predicted: number | null;
  /** 后端展平时补上，标明来自哪个服务。 */
  service?: string;
  port?: number;
}

export interface LocalAiServiceStatus {
  key: string;
  port: number;
  name: string;
  desc: string;
  /** 探测方式。旧后端返回里可能缺省，按 `llama` 处理。 */
  kind?: LocalAiKind;
  /** 真时只做了 TCP 探测，`model` 与 `tasks` 必定为空。 */
  tcpOnly: boolean;
  state: LocalAiState;
  model: string | null;
  /** 上游原始模型 id（`mlx-community/Qwen3-1.7B-4bit` 这种），写进 WorkBuddy 用这个。 */
  modelId?: string | null;
  /**
   * 能不能一键配置到 WorkBuddy，以及现在是什么状态：
   * - `off` 可配置但还没写
   * - `ours` 本程序写进去的，可以移除
   * - `present` 列表里已经有同 id 同端口的条目，但是用户手写的 —— 能用，不给移除
   * - `offline` 后端没在跑，先启动再配
   * - `unsupported` 不是 OpenAI 兼容后端（ComfyUI / 按需网关）
   */
  inject?: "off" | "ours" | "present" | "offline" | "unsupported";
  tasks: LocalAiTask[];
  /** ComfyUI 的版本 / 设备 / 队列。llama 服务为 null。 */
  meta?: LocalAiServiceMeta | null;
  /**
   * 这条从哪来：
   * - `config` 配置里声明的（含按需网关这类扫不到的）
   * - `auto` 从本机 llama-server 进程扫出来的，配置里没有
   */
  source?: "config" | "auto";
}

/** CPU / GPU 温度。读不到时为 null。 */
export interface LocalAiTemps {
  cpu: number | null;
  gpu: number | null;
  /** 实际使用的 smctemp 路径；未找到时为 null。 */
  smctemp: string | null;
}

/** 内存占用。三个字段同生同灭：读不到时都为 null。 */
export interface LocalAiMemory {
  /** 装机内存总字节数。 */
  total: number | null;
  /** 已用字节数，口径同「活动监视器」的 Memory Used。 */
  used: number | null;
  /** 已用占比，0–100，保留一位小数。 */
  usedPercent: number | null;
}

export interface LocalAiLogFile {
  name: string;
  size: number;
  /** 毫秒时间戳。 */
  mtime: number;
}

/** 一次探活的完整结果。 */
export interface LocalAiStatus {
  enabled: boolean;
  time: number;
  temps?: LocalAiTemps;
  memory?: LocalAiMemory | null;
  services: LocalAiServiceStatus[];
  tasks: LocalAiTask[];
  logs: {
    dir: string;
    dirExists: boolean;
    files: LocalAiLogFile[];
  };
  /** 「为什么看起来不对」的说明，例如日志目录不存在、未找到 smctemp。 */
  notes: string[];
}

/** 本机部署情况探测结果。只读，不改配置。 */
export interface LocalAiDetect {
  deployed: boolean;
  ports: {
    key: string;
    port: number;
    name: string;
    kind?: LocalAiKind;
    tcpOnly: boolean;
    listening: boolean;
  }[];
  /** 从 llama-server / ComfyUI 进程扫出来的后端。`inConfig` 为假说明配置里没写。 */
  discovered: { port: number; name: string; desc: string; kind?: LocalAiKind; inConfig: boolean }[];
  logDir: string;
  logDirExists: boolean;
  logFiles: number;
  smctemp: string | null;
}

/** 日志尾部内容。失败时只有 `error`。 */
export interface LocalAiLogTail {
  file?: string;
  size?: number;
  lines?: string[];
  error?: string;
}

// ---------------------------------------------------------------------------
// 模型摆渡（OC Ferry）
//
// 状态由 sidecar 直接产出，字段名沿用它的口径（phase / modelResults / sync）。
// 这里只声明界面真正读到的部分：多写一个字段就要多维护一处，读不到的按缺省处理。
// ---------------------------------------------------------------------------

export interface FerryModel {
  id: string;
  name: string;
  context?: number;
  output?: number;
  images?: boolean;
  toolcall?: boolean;
  reasoning?: boolean;
}

/** 一个模型的最近一次判定。source 是 `probe`（检测）或 `cache`（缓存）或 `request`（真实调用）。 */
export interface FerryVerdict {
  model: string;
  ok: boolean;
  category?: string;
  time?: string;
  source?: string;
  chatOnly?: boolean;
  durationMs?: number;
  error?: string;
  status?: number;
  code?: string;
}

export interface FerryStatus {
  running: boolean;
  phase: string;
  message?: string;
  endpoint?: string;
  port?: number;
  dataDir?: string;
  nodePath?: string;
  sidecarDir?: string;
  opencodeVersion?: string | null;
  models?: FerryModel[];
  availableModels?: string[];
  modelResults?: Record<string, FerryVerdict>;
  excludedModels?: string[];
  sync?: { count?: number; changed?: boolean; error?: string; time?: string; skipped?: boolean };
  probe?: { running: boolean; current?: string | null; active?: string[]; pending?: string[] };
  modelsFile?: string;
  useSystemProxy?: boolean;
  /** 「系统代理」开关能跟随的出口。configured=false 时开关没有意义，detail 是原因。 */
  systemProxy?: { configured: boolean; address?: string; detail?: string };
  updatedAt?: string;
}

export interface FerryLogTail {
  file?: string;
  lines: string[];
}

// ---------------------------------------------------------------------------
// 国际版摆渡
//
// 与模型摆渡（ferry）是两件事：ferry 借 opencode 的免费模型，这里借的是**国际版账号**
// 自己的模型额度。两者互不影响，可以同时开（端口不同）。
// ---------------------------------------------------------------------------

/** 国际版服务状态。`phase` 只有 stopped / ready 两种：起来就是 ready，没起来就 stopped。 */
export interface WbaiStatus {
  running: boolean;
  phase: "stopped" | "ready";
  message?: string;
  port: number;
  endpoint: string;
  dataDir?: string;
  loggedIn: boolean;
  account?: string | null;
  /** 自动路由：当前账号额度用尽时自动换下一个账号重试（持久化在 accounts.json）。 */
  autoRoute?: boolean;
  /** 目录规模。头部一行直接显示，省掉一次额外请求。 */
  models?: { total: number; free: number; selected: number };
}

/** 单个模型的探测结论。`status` 是后端归好类的档位，不直接对应上游错误码。 */
export interface WbaiVerdict {
  ok: boolean;
  status:
    | "ok"
    | "not_allowed"
    | "illegal"
    | "not_found"
    | "quota"
    | "rate_limit"
    | "timeout"
    | "unreachable"
    | "no_login"
    | "error";
  error?: string | null;
  ms?: number;
  at?: number;
  /** 免费额度用尽后上游给出的恢复时间（毫秒时间戳）；只有这类错误才有。 */
  resetAt?: number | null;
}

/** 模型目录里的一项。`credits` 是后端算好的短文案：「免费」/「0.29×」/「—」。 */
export interface WbaiModel {
  id: string;
  name: string;
  credits: string;
  free: boolean;
  input?: number | null;
  output?: number | null;
  images: boolean;
  tools: boolean;
  reasoning: boolean;
  selected: boolean;
  verdict?: WbaiVerdict | null;
  /** 撞限反推出来的额度上限（按条数）；没撞过限时为 null。 */
  observed?: WbaiObservedQuota | null;
}

/** 撞限那一刻当天该模型的已用条数（上限样本），多次一致才可信。 */
export interface WbaiObservedQuota {
  limit: number | null;
  consistent: boolean;
  samples: number;
  at: number | null;
  resetAt?: number | null;
}

export interface WbaiModels {
  models: WbaiModel[];
  source: string;
  total: number;
  free: number;
  selected: number;
  ready: number;
  catalogDir?: string;
  endpoint?: string;
}

export interface WbaiProbeResult {
  ok?: boolean;
  error?: string;
  results?: Record<string, WbaiVerdict>;
  probed?: number;
  taken?: number;
}

/** 国际版账号态（不联网，纯读本地 token）。 */
/** 本机已登录的一个国际版账号。 */
export interface WbaiAccountEntry {
  id: string;
  account?: string | null;
  /** 是不是当前正在用的那个 */
  current: boolean;
  expiresAt?: number | null;
  remainingDays?: number | null;
  expired: boolean;
  hasRefresh: boolean;
  savedAt?: number | null;
  /** 今天是否已经签过（成功或已签）；已签的不会再重复签到。 */
  checkedToday?: boolean;
  /** 今天签到失败（可重试）。 */
  checkinFailedToday?: boolean;
  lastCheckinMessage?: string | null;
}

export interface WbaiAccount {
  loggedIn: boolean;
  account?: string | null;
  expiresAt?: number | null;
  remainingDays?: number | null;
  hasRefresh?: boolean;
  currentId?: string | null;
  /** 本机登录过的全部账号，切换只影响之后的请求 */
  accounts?: WbaiAccountEntry[];
}

export interface WbaiLoginPoll {
  done: boolean;
  status: "pending" | "ok" | "error";
  account?: string | null;
  error?: string | null;
  expiresIn: number;
}

/** 国际版账号余额。字段口径与国内版 `CreditItem` 一致，只多了 id 与 label。 */
export interface WbaiCreditRow {
  id?: string | null;
  label?: string | null;
  ok: boolean;
  message?: string | null;
  total?: number | null;
  remain?: number | null;
  used?: number | null;
  unit?: string | null;
  nearestExpiry?: string | null;
  planName?: string | null;
  planCode?: string | null;
  planPaid?: boolean;
  planExpiresAt?: string | null;
  planAutoRenew?: boolean | null;
}

export interface WbaiCredits {
  ok: boolean;
  items: WbaiCreditRow[];
  message?: string | null;
  finishedAt?: number | null;
}

/** 按日合并后的用量。`count` 是请求条数，`credit` 是消耗的积分。 */
export interface WbaiUsageDay {
  date: string;
  credit: number;
  count: number;
}

export interface WbaiUsageRow {
  id?: string | null;
  label?: string | null;
  ok: boolean;
  message?: string | null;
  today: number;
  week: number;
  month: number;
  requests: number;
}

export interface WbaiUsage {
  ok: boolean;
  accounts: WbaiUsageRow[];
  days: WbaiUsageDay[];
  counts?: { today: number; week: number; month: number };
  message?: string | null;
  finishedAt?: number | null;
}

/** 单个 workbuddyAI 账号的签到结果。 */
export interface WbaiCheckinItem {
  id?: string | null;
  label?: string | null;
  ok: boolean;
  result?: "ok" | "already" | "error";
  message?: string | null;
}

export interface WbaiCheckinResult {
  ok?: boolean;
  skipped?: boolean;
  total: number;
  succeeded: number;
  failed: number;
  items: WbaiCheckinItem[];
  message?: string | null;
  finishedAt?: number | null;
}

export interface WbaiImportResult {
  ok?: boolean;
  count?: number;
  /** id 撞上用户自己配的模型而跳过的，要如实告诉用户，不能静默少导。 */
  skipped?: string[];
  file?: string;
  endpoint?: string;
  restart?: string;
  error?: string;
}

// ---------------------------------------------------------------------------
// 自定义模型（免费渠道）：数据来自本机网关 127.0.0.1:8901 的 /admin/api/state。
// 字段口径与网关一致，前端不再二次解释。
// ---------------------------------------------------------------------------

export interface FreeHubProvider {
  name: string;
  title: string;
  /** 网关内置目录里有的渠道（这些不给删，只给填 key） */
  builtin: boolean;
  endpoint: string;
  proxyAddr: string;
  keyPresent: boolean;
  apiKeyMasked: string;
  allowNoKey: boolean;
  disabled: boolean;
  note: string;
  login?: string | null;
  /** 免费额度一句话 */
  quota: string;
  /** 验证门槛：要不要手机 / 实名 / 绑卡 */
  verify: "phone" | "realname" | "card" | "none";
  /** 是否需要代理 */
  network: string;
  apply?: string | null;
  models: string[];
  modelLabels: Record<string, string>;
  inTier: { ok: number; fail: number; cooling: number; active: number; cooldownLeftMs: number };
  stats: { ok: number; fail: number };
  /** 质量位次：网关按 high → standard → all 三档算出来的排名依据（rank 越小越强） */
  quality?: { tier: string | null; rank: number };
}

export interface FreeHubState {
  ok: boolean;
  offline?: boolean;
  message?: string;
  tier?: string;
  tiers?: string[];
  queueSize?: number;
  skipped?: number;
  uptimeSec?: number;
  providers?: FreeHubProvider[];
  /** 各平台注入开关（网关原样返回，侧栏状态点与面板初始化共用） */
  inject?: Record<string, { enabled?: boolean; rotate?: string[]; inject?: string[] } | undefined>;
  /** Any 里各渠道的当日可用性自检结果（state 一并带出，侧栏/列表共用） */
  dailyCheck?: FreeHubDailyCheck;
  /** 三个网页额度平台的登录态（credential = 已经有可用凭据） */
  orcaterm?: { credential?: boolean; uin?: string };
  doubao?: { credential?: boolean; catalog?: unknown[] };
  antigravity?: { credential?: boolean; email?: string };
}

export interface FreeHubTestResult {
  ok: boolean;
  code: number;
  ms: number;
  text: string;
  error: string;
  model: string;
}

/**
 * 一键诊断：换台电脑不好用时，先看这四件事 ——
 * 网关跑的是哪版脚本、models.json 写进去没有、三个平台登没登录、日志最后几行。
 */
export interface FreeHubDiagnostics {
  appVersion: string;
  /** WorkBuddy 在运行 → 注入完必须重启它，否则模型列表还是旧的 */
  workbuddyRunning: boolean;
  gateway: {
    url: string;
    online: boolean;
    runningVersion: string | null;
    bundleVersion: string;
    uptimeSec: number | null;
    queueSize: number | null;
    skipped: number | null;
    message: string | null;
    nodeRunnable: boolean;
  };
  paths: {
    dir: string;
    config: string;
    models: string;
    modelsExists: boolean;
    modelsCount: number;
    plist: string;
  };
  providersWithKey: number;
  inject: {
    at?: number;
    ok?: boolean;
    message?: string;
    modelsPath?: string;
    modelsCount?: number;
    appVersion?: string;
  } | null;
  platforms: {
    orcaterm: { cookie: boolean; loggedIn: boolean | null; expired?: boolean; error?: string };
    doubao: { cookie: boolean; catalog: number; fallbackModels: number };
    antigravity: {
      refreshToken: boolean;
      loggedIn?: boolean | null;
      expired?: boolean;
      error?: string;
      quota: unknown;
    };
  };
  logs: { stderr: string; stdout: string; doubaoLogin: string; orcatermLogin: string };
}

/** 单个渠道的自检结果：ok=通，failed=不通（带上游原话），skipped=没测（带确定的原因） */
export interface FreeHubSelfcheckItem {
  key: string;
  title: string;
  model: string;
  status: "ok" | "failed" | "skipped";
  ms: number;
  answer?: string;
  upstream?: string;
  code?: number;
  message?: string;
}

export interface FreeHubSelfcheck {
  ok: boolean;
  offline?: boolean;
  message?: string;
  items: FreeHubSelfcheckItem[];
  passed?: number;
  total?: number;
  at?: number;
}

/** Any 里每个已配置渠道的每日可用性结果（按渠道名索引，跨天自动作废）。 */
export interface FreeHubDailyCheck {
  ok: boolean;
  /** 结果归属的自然日 YYYY-MM-DD；跨天后 ok=false，前端应重新触发自检 */
  day?: string;
  offline?: boolean;
  message?: string;
  items: {
    key: string;
    title: string;
    model: string;
    status: "ok" | "failed" | "skipped";
    ms: number;
    answer?: string;
    message?: string;
  }[];
  passed?: number;
  total?: number;
  at?: number;
}

/** OrcaTerm 免费模型：凭据在网关 config.json，这里只读状态、不持有 cookie。 */
export interface OrcaTermAccount {
  id: string;
  /** 腾讯云 uin（已登录才填） */
  uin: string;
  label: string;
  addedAt: number;
  /** 当前启用中的那个 */
  active: boolean;
  /** cookie 里还有 skey */
  alive: boolean;
}

export interface OrcaTermState {
  ok: boolean;
  offline?: boolean;
  message?: string;
  credential: boolean;
  /** 上游明确拒过这份 cookie（过期/被撤）：此时 credential 也是 false，但动作是「重新登录」 */
  expired?: boolean;
  error?: string;
  uin: string;
  /** 多账号：扫过的号都在 accounts[]，同一时间只有一个 activeId 生效 */
  activeId?: string;
  accounts?: OrcaTermAccount[];
  models: string[];
  injectSystem: string;
  autoLock: boolean;
  /** 网关侧累计成功/失败/冷却数（腾讯云没有额度查询接口，只能看用量） */
  stats?: { ok?: number; fail?: number; cooling?: number; active?: number };
  inject?: Partial<InjectEntry>;
}

export interface OrcaTermLoginStatus {
  ok: boolean;
  state: "idle" | "starting" | "waiting" | "success" | "error";
  message: string;
  uin: string;
  credential: boolean;
}

/** 豆包网页额度：cookie 在网关 config.json，前端只读状态。 */
/** 官方下发的单个模型（来自 /alice/slot/action_bar_v3/brief_list，动态变化） */
export interface DoubaoModel {
  id: string;
  key: string;
  name: string;
  agentMode: number;
  modeId: string;
  need: number;
  effort: number;
  tag: string;
  window: number;
}

export interface DoubaoState {
  ok: boolean;
  offline?: boolean;
  message?: string;
  credential: boolean;
  checkedToday: boolean;
  checkinState?: string;
  lastCheckin: string;
  models: string[];
  /** 官方当前全部可选模型（面板按这份渲染，不再写死） */
  catalog?: DoubaoModel[];
  catalogAt?: number;
  autoCheckin: boolean;
  inject?: Partial<InjectEntry>;
}

export interface DoubaoQuotaGroup {
  label: string;
  total: number | null;
  used: number | null;
  remaining: number | null;
  usedPercent: number | null;
  expireAt: number;
}

export interface DoubaoUsage {
  date: string;
  calls: number;
  chars: number;
  models: Record<string, number>;
  last: string;
}

export interface DoubaoQuota {
  ok: boolean;
  remaining: number;
  plan: string;
  exhausted: boolean;
  groups: DoubaoQuotaGroup[];
  usage: DoubaoUsage | null;
  checkin: { date?: string; result?: string; message?: string; code?: number } | null;
  detailUrl: string;
  updatedAt: number;
}

export interface DoubaoLoginStatus {
  ok: boolean;
  state: "idle" | "starting" | "waiting" | "success" | "error";
  message: string;
  credential: boolean;
  checkedToday: boolean;
}

// ---------------------------------------------------------------------------
// 注入开关：决定哪些模型出现在 WorkBuddy 模型列表里
// ---------------------------------------------------------------------------

export interface InjectEntry {
  /** 平台开关：关掉就从 models.json 清掉该平台全部条目 */
  enabled: boolean;
  /** 「自动轮换」内部依次试哪些模型 */
  rotate: string[];
  /** 真正写进 WorkBuddy 的条目（auto + 勾选的单独模型） */
  inject: string[];
}

export interface InjectConfig {
  orcaterm?: InjectEntry;
  doubao?: InjectEntry;
  antigravity?: InjectEntry;
  loomy?: InjectEntry;
  [key: string]: InjectEntry | undefined;
}

// ---------------------------------------------------------------------------
// Loomy（讯飞桌面 AI 助理）
// ---------------------------------------------------------------------------

export interface LoomyQuota {
  balance: number;
  /** 每日赠送，消耗优先于永久积分，次日刷新 */
  dailyBalance: number;
  available: number;
  updatedAt: number;
}

/** 每日签到态：status/businessDate/resetsAt 都来自服务端 summary，本机只补「上次结果」 */
export interface LoomyCheckin {
  status: "available" | "claimed" | "inactive" | "unknown";
  amount: number;
  businessDate: string;
  resetsAt: string;
  claimedToday: boolean;
  autoCheckin: boolean;
  lastResult: "" | "ok" | "already" | "failed" | "blocked";
  lastMessage: string;
  lastAt: number;
}

export interface LoomyCheckinResult {
  ok: boolean;
  already?: boolean;
  message?: string;
  amount?: number;
  businessDate?: string;
  error?: string;
  code?: string;
  /** 需要人机验证：在浏览器里打开 verifyUrl，验证页自己回传结果 */
  needVerify?: boolean;
  verifyUrl?: string;
  challenge?: { verificationId: string; captchaId: string; expiresAt: number };
  points?: LoomyQuota;
  checkin?: LoomyCheckin | null;
}

export interface LoomyModel {
  id: string;
  name: string;
  /** 积分倍率，0 表示清单里没标 */
  multiplier: number;
  contextLength?: number;
}

export interface LoomyAccount {
  id: string;
  /** 已脱敏：138****8000 */
  phone: string;
  userid: string;
  expireAt: number;
  daysLeft: number | null;
  addedAt: number;
  active: boolean;
  /** 登录态已过期，需要重新网页登录 */
  dead: boolean;
  selected: string[];
  quota: LoomyQuota | null;
}

export interface LoomyState {
  ok: boolean;
  offline?: boolean;
  message?: string;
  credential: boolean;
  expired?: boolean;
  error?: string;
  /** 当前启用账号（已脱敏） */
  phone: string;
  userid: string;
  expireAt: number;
  daysLeft: number | null;
  /** 当前启用账号已勾选的模型 */
  models: string[];
  labels: Record<string, string>;
  /** 当前启用账号能用的全部模型 */
  catalog: LoomyModel[];
  accounts: LoomyAccount[];
  activeId: string;
  quota: LoomyQuota | null;
  /** 每日签到态（服务端 summary + 本机记录） */
  checkin?: LoomyCheckin | null;
  inject: Partial<InjectEntry>;
}

// ---------------------------------------------------------------------------
// Croli：网页登录（Clerk OAuth）+ 多账号 + 积分与每日签到
// ---------------------------------------------------------------------------

export interface CroliAccount {
  id: string;
  email: string;
  name: string;
  active: boolean;
  /** access token 的过期时间（毫秒时间戳） */
  expiresAt: number;
  expired: boolean;
  daysLeft: number;
  savedAt: number;
}

export interface CroliBalance {
  ok: boolean;
  amount: number | null;
  error?: string;
  raw?: unknown;
}

export interface CroliCheckin {
  ok: boolean;
  done: boolean;
  taskId?: string | null;
  label?: string | null;
  error?: string;
  raw?: unknown;
}

export interface CroliState {
  ok: boolean;
  accounts: CroliAccount[];
  activeId: string;
  loggedIn: boolean;
  issuer: string;
  balance: CroliBalance | null;
  checkin: CroliCheckin | null;
  error: string;
}

export interface CroliLoginStart {
  loginId: string;
  authUrl: string;
  expiresIn: number;
}

export interface CroliLoginPoll {
  done: boolean;
  status: "pending" | "exchanging" | "ok" | "error";
  error?: string;
  expiresIn: number;
}

export interface CroliCheckinResult {
  ok: boolean;
  message?: string;
  awarded?: number | null;
  error?: string;
  raw?: unknown;
}

export interface CroliModelInfo {
  id: string;
  name: string;
}

/** 当前账号能用的模型 + 已经注入几条 */
export interface CroliModelsResult {
  ok: boolean;
  count: number;
  models: CroliModelInfo[];
  /** models.json 里带 croli 归属标记的条目数 */
  injected: number;
  url: string;
  error: string;
}

export interface CroliInjectResult {
  ok: boolean;
  count: number;
  message?: string;
  error?: string;
}

export interface LoomyLoginStart {
  ok: boolean;
  started: boolean;
  url: string;
  /** 浏览器是否被成功唤起 */
  opened: boolean;
  message: string;
}

export interface LoomyLoginStatus {
  ok: boolean;
  state: "idle" | "waiting" | "success" | string;
  message?: string;
  credential?: boolean;
  accounts?: number;
  activeId?: string;
  phone?: string;
  expired?: boolean;
  error?: string;
}

// ---------------------------------------------------------------------------
// Antigravity（Google Cloud Code Assist）
// ---------------------------------------------------------------------------

export interface AntigravityModel {
  id: string;
  label: string;
  /** 0~1，null 表示接口没给 */
  remaining: number | null;
  resetAt: string;
}

export interface AntigravityQuotaBucket {
  window: string;
  remaining: number;
  resetAt: string;
}

export interface AntigravityQuotaGroup {
  label: string;
  description: string;
  buckets: AntigravityQuotaBucket[];
}

export interface AntigravityQuota {
  ok: boolean;
  login: boolean;
  email: string;
  project: string;
  plan: string;
  models: AntigravityModel[];
  groups: AntigravityQuotaGroup[];
  error?: string;
  updatedAt: number;
}

export interface AntigravityState {
  ok: boolean;
  offline?: boolean;
  message?: string;
  credential: boolean;
  /** 上游判过这份 token 不可用（401 / 地区限制）：重新登录未必有用，看 error 里的原因 */
  expired?: boolean;
  error?: string;
  email: string;
  plan: string;
  models: string[];
  labels: Record<string, string>;
  quotaAge: number;
  inject: Partial<InjectEntry>;
}

export interface AntigravityLoginStatus {
  ok: boolean;
  state: "idle" | "starting" | "waiting" | "success" | "error";
  message: string;
  url?: string;
  credential: boolean;
  email: string;
}

/**
 * 一条模型报错。
 *
 * 两个来源共用这个形状：本进程的国际版摆渡，以及 8901 网关自己记的。
 * `channel` 决定它显示在哪个页面（wbai / custom / doubao / orcaterm / antigravity），
 * `source` 是具体上游名。
 */
export interface ModelError {
  id: number;
  /** 毫秒时间戳 */
  ts: number;
  channel: string;
  source: string;
  model: string;
  /** 上游状态码；流中断这类没有 HTTP 语义的记 0。 */
  status: number;
  message: string;
  /** 去重窗口内重复出现的次数 */
  count: number;
}

// ---------------------------------------------------------------------------
// 蚂蚁数科 MaaS（Token Plan for Agent，只读）
// ---------------------------------------------------------------------------

export interface MaasPackage {
  instanceUniqueId: string;
  packageCode: string;
  packageName: string;
  packageDisplayName: string;
  totalCredit: number | null;
  remainingCredit: number | null;
  usedCredit: number | null;
  effectiveTime: string;
  expireTime: string;
  status: string;
  expireDays: number | null;
  isCurrentDeducting?: boolean | null;
  sourceType: string;
}

export interface MaasOverview {
  totalCredit: number | null;
  totalRemainingCredit: number | null;
  totalConsumedCredit: number | null;
  monthlyConsumedCredit: number | null;
  nearestExpireDays: number | null;
  nearestExpirePackageName: string;
  activePackages: MaasPackage[];
}

export interface MaasReferralRecord {
  friendIdMasked?: string;
  bindChannel?: string;
  bindTime?: string;
  rewardedCredit?: number;
  [key: string]: unknown;
}

export interface MaasReferral {
  eligible: boolean;
  referralCode: string;
  inviteUrl: string;
  invitedCount: number | null;
  earnedCredit: number | null;
  recentRecords: MaasReferralRecord[];
}

export interface MaasLiveModel {
  id: string;
  name: string;
  provider?: string;
}

export interface MaasSnapshot {
  fetchedAt: number;
  overview: MaasOverview | null;
  packages: MaasPackage[];
  referral: MaasReferral | null;
  models?: MaasLiveModel[];
  warnings?: string[];
}

export interface MaasAccount {
  id: string;
  uid: string;
  tenantId: string;
  name: string;
  loginName: string;
  email: string;
  active: boolean;
  savedAt: number;
  status: string;
  error: string;
  checkedAt: number;
  hasApiKey: boolean;
  apiKeyMask: string;
  snapshot: MaasSnapshot | null;
}

/** 面板里一个可配置到 WorkBuddy 的 MaaS 模型 */
export interface MaasModel {
  id: string;
  name: string;
  vendor: string;
  /** 参考积分消耗倍率（以 qwen3.7-plus = 1x 为基准），官方未公布时为 null */
  multiplier: number | null;
  multiplierText: string;
  scene: string;
  /** live = 控制台实时清单；docs = 内置文档快照 */
  source: string;
  configured: boolean;
}

export interface MaasState {
  accounts: MaasAccount[];
  activeId: string;
  models?: MaasModel[];
  configuredModels?: string[];
}

/** 保存 API Key / 配置模型 / 一键配置 的结果 */
export interface MaasActionResult {
  ok: boolean;
  message: string;
  state: MaasState;
}

export interface MaasLoginPoll {
  done: boolean;
  status: string;
  error?: string;
  message?: string;
  state?: MaasState;
}

/** 软件内更新：检查更新清单的结果 */
export interface UpdateInfo {
  available: boolean;
  currentVersion: string;
  /** 新版本号，仅 available 时有值 */
  version?: string;
  /** 更新说明（latest.json 的 notes） */
  notes?: string | null;
  pubDate?: string | null;
}

/** 更新包下载进度 */
export interface UpdateProgress {
  downloaded: number;
  total?: number | null;
}

// ---------------------------------------------------------------------------
// MegaSeek（megaseek.dev）：每日 100M Token 免费额度
// ---------------------------------------------------------------------------

export interface MegaSeekLimits {
  dailyTokens: number;
  rpm: number;
  concurrency: number;
  /** 控制台 limits.context_tokens；0 表示未声明 */
  contextTokens: number;
}

export interface MegaSeekQuota {
  used: number;
  /** 下次重置时间（Unix 秒，UTC 00:00 = 北京时间 08:00） */
  resetAt: number;
}

export interface MegaSeekServerKey {
  id: string;
  prefix: string;
  name: string;
  status: string;
  /** 创建时间（Unix 秒） */
  createdAt: number;
}

export interface MegaSeekUsageDay {
  day: string;
  requests: number;
  promptTokens: number;
  completionTokens: number;
  quotaTokens: number;
}

export interface MegaSeekSnapshot {
  fetchedAt: number;
  email: string;
  planId: string;
  credits: number;
  planExpiresAt: number | null;
  limits: MegaSeekLimits;
  quota: MegaSeekQuota;
  keys: MegaSeekServerKey[];
  usage: MegaSeekUsageDay[];
  warnings: string[];
}

export interface MegaSeekAccount {
  id: string;
  email: string;
  active: boolean;
  savedAt: number;
  status: string;
  error: string;
  checkedAt: number;
  hasApiKey: boolean;
  apiKeyMask: string;
  snapshot: MegaSeekSnapshot | null;
}

export interface MegaSeekModel {
  id: string;
  name: string;
  vendor: string;
  maxInputTokens: number;
  dailyTokens: number;
  rpm: number;
  concurrency: number;
  configured: boolean;
}

export interface MegaSeekState {
  accounts: MegaSeekAccount[];
  activeId: string;
  models: MegaSeekModel[];
  configuredModels: string[];
}

/** 保存 / 生成 / 测试 Key、配置模型的结果 */
export interface MegaSeekActionResult {
  ok: boolean;
  message: string;
  state: MegaSeekState;
}

export interface MegaSeekLoginPoll {
  done: boolean;
  status: string;
  error?: string;
  message?: string;
  state?: MegaSeekState;
}
