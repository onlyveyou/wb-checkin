/**
 * Loomy（讯飞桌面 AI 助理）额度接入
 *
 * 与另外三个网页额度渠道（OrcaTerm / 豆包 / Antigravity）的差别：Loomy 的模型网关
 * 本身就是 OpenAI 兼容的，不需要翻译协议 —— 拿到登录态，把请求头带上就能直接反代。
 *
 * 两段上游：
 *   1. account.xfinfr.com —— 账号服务，HMAC-SHA1 签名；`/login/account/getPuKey`
 *      发一把 RSA-1024 公钥 + rcode（**服务端 nonce，不是验证码**），密码用
 *      RSA/PKCS#1 v1.5 加密后 POST `/login/account/byPwd`，换回 14 天 session。
 *   2. loomyad.xunfei.cn/api/v1 —— 模型网关，`Authorization: Bearer <session>`。
 *      必须带 `traceparent`，否则上游会挂到超时（客户端源码里写死的约束）；
 *      `loomy-version` 只做存在性检查。
 *
 * 登录走账号服务的短信通道（`/login/phone/sendMsgCode` → `/login/phone/checkCode`），
 * 由网关自带的登录页在浏览器里完成，所以没有密码、也没有验证码图片。
 *
 * 这里只做「登录 / 模型清单 / 积分额度」三件事，聊天转发由 gateway.mjs 的通用
 * curl 通道完成（见 curlArgs 里 kind === 'loomy' 的分支）。
 *
 * 常量（accessKeyId / secret）是官方客户端每个安装包都带的客户端常量，用途仅为
 * 向账号服务换 session，不是服务端密钥。账号密码只存本机 config.json。
 */
import { spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import { existsSync } from 'node:fs';

const CURL = process.env.CURL_PATH || (process.platform === 'win32'
  ? (existsSync('C:\\Windows\\System32\\curl.exe') ? 'C:\\Windows\\System32\\curl.exe' : 'curl.exe')
  : '/usr/bin/curl');

export const ACCOUNT_BASE = 'https://account.xfinfr.com';
export const MODEL_BASE = 'https://loomyad.xunfei.cn/api/v1';
export const LOOMY_VERSION = '0.9.39';
export const SESSION_SECONDS = 14 * 24 * 3600;
/** 剩余不足一天就提前重登，免得用户刚好卡在过期点上 */
export const RENEW_BEFORE_SECONDS = 24 * 3600;

const AK_ID = '2thryby66wxi53sk';
const AK_SECRET = 'zsak6eadrbawz683wf5r3m2snrwj868r';

/** 上游拉不到清单时的兜底（id / 显示名 / 积分倍率，与客户端一致） */
export const FALLBACK_MODELS = [
  { id: 'spark-x', name: 'Spark X2.5 (x0.1)', multiplier: 0.1 },
  { id: 'qwen3.8-flash', name: 'qwen 3.8 flash (x0.8)', multiplier: 0.8 },
  { id: 'GLM-5.3-Flash', name: 'GLM 5.3 Flash (x0.8)', multiplier: 0.8 },
  { id: 'deepseek-v4-flash-0731', name: 'DeepSeek V4 Flash (x3.0)', multiplier: 3.0 },
  { id: 'mimo-v2.5', name: 'MiMo V2.5 (x3.3)', multiplier: 3.3 },
  { id: 'MiniMax-M3', name: 'MiniMax M3 (x4.0)', multiplier: 4.0 },
  { id: 'Kimi-k2.6', name: 'Kimi k2.6 (x6.5)', multiplier: 6.5 },
  { id: 'qwen-3.8-max', name: 'Qwen 3.8 Max (x12.0)', multiplier: 12.0 },
];

const DEFAULT_MODEL = 'deepseek-v4-flash-0731';

// ── 底层 HTTP：一律走系统 curl（与 gateway.mjs 一致，能读 config.proxy）─────
function curlJson(url, { method = 'POST', headers = {}, body = '', timeout = 30, proxy = '' } = {}) {
  const args = ['-sS', '--max-time', String(Math.max(5, timeout)), '-X', method, url, '-w', '\n@@%{http_code}'];
  if (proxy) args.push('--proxy', proxy);
  for (const [k, v] of Object.entries(headers)) args.push('-H', `${k}: ${v}`);
  if (body) args.push('--data-binary', '@-');
  const r = spawnSync(CURL, args, {
    input: body || undefined, encoding: 'utf8', timeout: (timeout + 5) * 1000, maxBuffer: 8 * 1024 * 1024,
  });
  if (r.error) throw new Error(`请求 ${url} 失败：${r.error.message}`);
  const out = String(r.stdout || '');
  const at = out.lastIndexOf('@@');
  const status = at === -1 ? 0 : parseInt(out.slice(at + 2).trim(), 10) || 0;
  const text = at === -1 ? out : out.slice(0, at);
  let json = null;
  try { json = JSON.parse(text); } catch {}
  return { status, text, json };
}

// ── 账号服务签名（9 行 stringToSign，末两行为空但必须保留）────────────────
function escapeSegment(value) {
  return encodeURIComponent(String(value)).replace(/[!'()*]/g, (c) => `%${c.charCodeAt(0).toString(16).toUpperCase()}`);
}

function escapedPath(p) {
  let s = p.startsWith('/') ? p : '/' + p;
  if (s.length > 1 && s.endsWith('/')) s = s.slice(0, -1);
  return s.split('/').map((seg) => (seg ? escapeSegment(seg) : '')).join('/');
}

function contentMd5(body) {
  return body ? crypto.createHash('md5').update(body, 'utf8').digest('base64') : '';
}

function signHeaders(method, path, body) {
  const date = new Date().toUTCString();
  const nonce = crypto.randomUUID();
  const contentType = 'application/json';
  const stringToSign = [
    method.toUpperCase(), escapedPath(path), '', contentMd5(body), contentType, date, nonce, '', '',
  ].join('\n');
  const signature = crypto.createHmac('sha1', AK_SECRET).update(stringToSign, 'utf8').digest('base64');
  const headers = {
    Authorization: `account ${AK_ID}:${signature}`,
    Date: date,
    Nonce: nonce,
    'Content-Type': contentType,
  };
  const md5 = contentMd5(body);
  if (md5) headers['Content-MD5'] = md5;
  return headers;
}

function accountBase(param) {
  return {
    appid: 'GM3LOOMY',
    modelid: 'Web',
    version: '1.0.0',
    devid: 'web',
    ua: 'Loomy|Desktop|Electron|macOS',
    traceid: crypto.randomBytes(16).toString('hex'),
    ...param,
  };
}

function accountCall(pathname, payload, { timeout = 30, proxy = '' } = {}) {
  const body = payload ? JSON.stringify(payload) : '';
  const r = curlJson(`${ACCOUNT_BASE}${pathname}`, {
    method: 'POST', headers: signHeaders('POST', pathname, body), body, timeout, proxy,
  });
  if (!r.json) {
    throw new Error(`账号服务返回 HTTP ${r.status || '?'}：${String(r.text).slice(0, 160) || '空响应'}`);
  }
  const code = String(r.json.code ?? r.json.errorCode ?? '');
  if (code && code !== '000000') {
    const msg = r.json.desc || r.json.message || code;
    if (/HMAC signature cannot be verified/i.test(msg)) {
      throw new Error(`账号服务拒绝了客户端签名（${msg}）：客户端常量和当前服务端版本可能已不匹配`);
    }
    throw new Error(msg);
  }
  return r.json;
}

function rsaEncrypt(pubkeyB64, plaintext) {
  const der = Buffer.from(String(pubkeyB64) + '='.repeat((4 - (String(pubkeyB64).length % 4)) % 4), 'base64');
  const key = crypto.createPublicKey({ key: der, format: 'der', type: 'spki' });
  return crypto.publicEncrypt({ key, padding: crypto.constants.RSA_PKCS1_PADDING }, Buffer.from(plaintext, 'utf8'))
    .toString('base64');
}

function normalizePhone(phone) {
  const loginid = String(phone || '').replace(/\s|-/g, '');
  if (!/^\d{11}$/.test(loginid)) throw new Error('手机号要填 11 位');
  return loginid;
}

/** 从账号服务返回的任意一层 data 里取 session / userid / phone */
function pickSession(payload) {
  const node = payload && typeof payload.data === 'object' && payload.data ? payload.data : payload;
  const session = String(node?.session || '');
  if (!session) throw new Error('登录成功但没拿到 session');
  return {
    session,
    userid: String(node?.userid || node?.userId || ''),
    phone: String(node?.phone || node?.loginid || ''),
    expireAt: Math.floor(Date.now() / 1000) + SESSION_SECONDS,
  };
}

/**
 * 发短信验证码。返回 `{msgid, phone, expire}`，msgid 要在 checkCode 时回传。
 * 同一个手机号有频控（60 秒），上游拒绝时把原话抛出去。
 */
export function sendSmsCode(phone, { proxy = '', timeout = 30 } = {}) {
  const loginid = normalizePhone(phone);
  const payload = accountCall('/login/phone/sendMsgCode', {
    base: accountBase(),
    param: { ccode: '86', phone: loginid, expire: 300 },
  }, { proxy, timeout });
  const node = payload && typeof payload.data === 'object' && payload.data ? payload.data : payload;
  const msgid = String(node?.msgid || node?.msgId || '');
  if (!msgid) throw new Error('验证码已发出，但上游没返回 msgid');
  return { msgid, phone: loginid, expire: 300 };
}

/** 短信验证码换 session（这一步返回的就是 14 天登录态） */
export function loginBySms(phone, code, msgid, { proxy = '', timeout = 30 } = {}) {
  const loginid = normalizePhone(phone);
  const mcode = String(code || '').replace(/\D/g, '');
  if (mcode.length < 4) throw new Error('验证码不对');
  if (!msgid) throw new Error('缺少 msgid，请重新获取验证码');
  const payload = accountCall('/login/phone/checkCode', {
    base: accountBase(),
    param: { ccode: '86', phone: loginid, mcode, msgid, expire: SESSION_SECONDS },
  }, { proxy, timeout });
  const got = pickSession(payload);
  return { ...got, phone: got.phone || loginid };
}

/** 用 session 反查账号资料（主要拿手机号给多账号列表命名） */
export function queryBaseInfo(session, { proxy = '', timeout = 20 } = {}) {
  if (!session) return null;
  try {
    const payload = accountCall('/userinfo/query/baseInfo', {
      base: accountBase(), param: { session },
    }, { proxy, timeout });
    const node = payload && typeof payload.data === 'object' && payload.data ? payload.data : payload;
    return {
      phone: String(node?.phone || node?.loginid || ''),
      userid: String(node?.userid || node?.userId || ''),
      nickname: String(node?.nickname || node?.name || ''),
    };
  } catch {
    // 资料拿不到不影响使用：session 能拉模型就够了
    return null;
  }
}

/**
 * 手机号 + 密码登录（备用，面板已不走这条路）。
 * 密码必须是**讯飞账号中心设置过**的密码；Loomy 客户端本身只有短信登录。
 */
export function loginByPassword(phone, password, { proxy = '', timeout = 30 } = {}) {
  const loginid = normalizePhone(phone);
  if (!password) throw new Error('请填讯飞账号密码');

  const base = accountBase();
  const pk = accountCall('/login/account/getPuKey', { base }, { proxy, timeout });
  const data = pk.data || {};
  const pukey = data.pukey || '';
  const rcode = data.rcode || '';
  if (!pukey) throw new Error('getPuKey 没返回公钥');

  const payload = accountCall('/login/account/byPwd', {
    base: accountBase(),
    param: {
      loginid,
      password: rsaEncrypt(pukey, password),
      rcode,
      type: 1,
      expire: SESSION_SECONDS,
    },
  }, { proxy, timeout });

  const node = payload.data && typeof payload.data === 'object' ? payload.data : payload;
  const session = String(node.session || '');
  if (!session) throw new Error('登录成功但没拿到 session');
  return {
    session,
    userid: String(node.userid || node.userId || ''),
    phone: String(node.phone || loginid),
    expireAt: Math.floor(Date.now() / 1000) + SESSION_SECONDS,
  };
}

/** 模型网关请求头：Authorization 与 token 都发；traceparent 缺了上游会挂住 */
/**
 * 模型网关的请求头。
 *
 * `X-Loomy-Request-Purpose` 是**准入必需项**，不是可选的元信息：缺它时上游在参数
 * 校验通过后直接静默丢弃，连接挂到超时、0 字节、连错误码都不给（实测同一账号
 * 0.9.38 无 purpose → 40s 挂死；0.9.39 带 purpose → 正常 200）。
 * 官方客户端对 models / points / chat 一律带 `chat.message`，这里保持一致。
 */
export function modelHeaders(session) {
  const rnd = (n) => {
    const alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789';
    let s = '';
    for (let i = 0; i < n; i++) s += alphabet[crypto.randomInt(alphabet.length)];
    return s;
  };
  return {
    Accept: 'application/json',
    'Content-Type': 'application/json; charset=utf-8',
    Authorization: `Bearer ${session}`,
    token: session,
    traceparent: `00-${crypto.randomBytes(16).toString('hex')}-${crypto.randomBytes(8).toString('hex')}-01`,
    'loomy-version': LOOMY_VERSION,
    'X-Loomy-Request-Purpose': 'chat.message',
    // 以下三个是官方客户端每轮都带的归因头（loomy2api / dsh-router 两端逆向都已确认）。
    // 上游按 chatid 归档会话，缺了会被当成无归属调用排到更慢的池子里。
    chatid: `chat-${rnd(21)}`,
    msgid: `msg-${rnd(21)}`,
    invokeorigin: 'user',
  };
}

/**
 * 模型网关的请求体。
 *
 * Loomy 目录里每个模型都声明了 `reasoning_efforts: [none, low, medium, high, xhigh]`，
 * 上游默认走 `low`。低档思考在长 system + 全量历史下能把首帧拖到 40–100 秒；官方客户端
 * 对短提示会同时用 `enable_thinking:false` / `chat_template_kwargs` / `/no_think` 三招压掉思考。
 * 这里默认注入 `none`，把「能不能拿到回复」放在「想得深不深」之前；
 * 需要思考时用 `WB_LOOMY_EFFORT=low|medium|high` 打开。
 */
export function loomyBody(body) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) return body;
  const out = { ...body };
  const forced = process.env.WB_LOOMY_EFFORT === undefined ? 'none' : String(process.env.WB_LOOMY_EFFORT);
  const explicit = out.reasoning_effort !== undefined
    || out.enable_thinking !== undefined
    || out.chat_template_kwargs !== undefined;
  if (!explicit && forced) {
    out.reasoning_effort = forced;
    // 只传 reasoning_effort 不够：实测仍会输出 reasoning_content（usage 里 reasoning_tokens=51）。
    // 官方客户端压思考时三招齐上，这里对齐同样的写法。
    if (forced === 'none') {
      out.enable_thinking = false;
      out.chat_template_kwargs = { ...(out.chat_template_kwargs || {}), enable_thinking: false };
    }
  }
  return out;
}

/** 模型清单 → `[{id, name, multiplier}]`；名称里的 `(x3.0)` 解析成倍率 */
export function fetchModels(session, { proxy = '', timeout = 45 } = {}) {
  const r = curlJson(`${MODEL_BASE}/models`, { method: 'GET', headers: modelHeaders(session), timeout, proxy });
  if (r.status === 401 || r.status === 403) throw new Error('登录态已失效（401），请重新登录 Loomy');
  if (!r.json) throw new Error(`模型清单返回 HTTP ${r.status}`);
  const list = Array.isArray(r.json.data) ? r.json.data : (Array.isArray(r.json.models) ? r.json.models : []);
  const models = list.map((m) => {
    const name = String(m.name || m.id || '');
    const hit = name.match(/x\s*([\d.]+)/i);
    return {
      id: String(m.id || name),
      name,
      multiplier: hit ? Number(hit[1]) : 0,
      contextLength: Number(m.context_length || 0) || 0,
    };
  }).filter((m) => m.id);
  return models.length ? models : FALLBACK_MODELS.map((m) => ({ ...m }));
}

/** 积分账本：`availableBalance = 永久 balance + 每日 dailyBalance` */
export function fetchQuota(session, { proxy = '', timeout = 30 } = {}) {
  const r = curlJson(`${MODEL_BASE}/points/records?record_type=all&page_no=1&page_size=1`, {
    method: 'GET', headers: modelHeaders(session), timeout, proxy,
  });
  if (r.status === 401 || r.status === 403) throw new Error('登录态已失效（401），请重新登录 Loomy');
  if (!r.json) throw new Error(`额度接口返回 HTTP ${r.status}`);
  const d = r.json.data || {};
  return {
    balance: Number(d.balance ?? 0),
    dailyBalance: Number(d.dailyBalance ?? 0),
    available: Number(d.availableBalance ?? ((d.balance ?? 0) + (d.dailyBalance ?? 0))),
    updatedAt: Math.floor(Date.now() / 1000),
  };
}

/**
 * session 是否可用 —— **只看有没有 session，不看本地估算的 expireAt**。
 *
 * 上游登录响应只有 {session, userid, phone}，根本没有到期时刻。expireAt 是我们
 * 按「登录时刻 + 14 天」估的，不是事实：实测超过 14 天后上游照常放行，
 * 但这里一旦拿估算值卡人，账号就会在满两周那天被自己锁死（请求根本不发出去）。
 * 所以判定权交给上游：真失效会返回 020002 / 100002，那时 classify 会把它标成
 * 账号级失效并提示重新登录。expireAt 只留着给面板显示「大约剩几天」。
 */
export function sessionAlive(provider) {
  return Boolean(String(provider?.session || ''));
}

/**
 * 面板上的「大约剩几天」—— 纯展示，**不参与任何可用性判断**。
 * 过了估算期就返回 null（前端显示「登录态有效期未知」），而不是「剩 0 天」：
 * 上游不给到期时刻，估算期过了照样能用，写 0 天只会让人以为已经废了。
 */
export function daysLeft(provider) {
  const exp = Number(provider?.expireAt || 0);
  if (!exp) return null;
  const left = (exp - Date.now() / 1000) / 86400;
  return left > 0 ? Math.round(left * 10) / 10 : null;
}

export { DEFAULT_MODEL };

// ── 自检入口：`node loomy.mjs probe` 只调 getPuKey（无副作用），验证签名是否还对 ──
if (process.argv[1] && process.argv[1].endsWith('loomy.mjs')) {
  const cmd = process.argv[2] || 'probe';
  if (cmd === 'probe') {
    try {
      const j = accountCall('/login/account/getPuKey', { base: accountBase() });
      const d = j.data || {};
      console.log(JSON.stringify({
        ok: true, code: j.code ?? '', rcode: Boolean(d.rcode), pukeyLen: String(d.pukey || '').length,
      }));
    } catch (e) {
      console.log(JSON.stringify({ ok: false, error: e.message }));
      process.exitCode = 1;
    }
  } else if (cmd === 'login') {
    const phone = process.argv[3];
    const password = process.argv[4];
    try {
      const got = loginByPassword(phone, password);
      const models = fetchModels(got.session);
      const quota = fetchQuota(got.session);
      console.log(JSON.stringify({ ok: true, expireAt: got.expireAt, models: models.length, quota }, null, 2));
    } catch (e) {
      console.log(JSON.stringify({ ok: false, error: e.message }));
      process.exitCode = 1;
    }
  } else {
    console.log(JSON.stringify({ ok: false, error: `未知命令 ${cmd}` }));
    process.exitCode = 1;
  }
}
