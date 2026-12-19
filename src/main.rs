//! 夜雨自有解析 Rust 服务：网易云 + 酷我 + 酷狗，逐平台真字节通。
//! 主链路 Go 服务不动；协议与现行 lx 形状同形，App 不用改。
//! 扫码登录/保活状态机为自有实现，只借「扫码→存 cookie→定时刷新」的思路，
//! 不抄任何 AGPL 代码。

use axum::{
    extract::{Path, Query, Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Json, Response},
    routing::{get, post},
    Router,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex;

// ---------- 音质梯子 ----------

/// 母带梯子：master→flac→320k→128k。flac24bit 请求从 flac 起试。
pub fn ladder(requested: &str) -> Vec<&'static str> {
    let all = ["master", "flac", "320k", "128k"];
    let start = match requested {
        "master" => 0,
        "flac24bit" | "flac" => 1,
        "320k" => 2,
        "128k" => 3,
        _ => return vec![],
    };
    all[start..].to_vec()
}

fn wy_level(quality: &str) -> &'static str {
    match quality {
        "master" => "jymaster",
        "flac" => "lossless",
        "320k" => "exhigh",
        _ => "standard",
    }
}

/// 按上游真实 level/br/type 报档，不冒充。
pub fn actual_quality(level: &str, br: i64, ty: &str, requested: &str) -> &'static str {
    match level {
        "jymaster" => return "master",
        "hires" => return "flac24bit",
        "lossless" => return "flac",
        _ => {}
    }
    if ty.eq_ignore_ascii_case("flac") {
        return "flac";
    }
    match br {
        1..=128_000 => "128k",
        128_001..=320_000 => "320k",
        _ => match requested {
            "master" => "master",
            "flac" => "flac",
            "320k" => "320k",
            _ => "128k",
        },
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Chain {
    pub url: String,
    pub qual: &'static str,
    pub trial: bool,
    pub expi: i64,
    pub size: i64,
}

/// 梯子编排：完整链首链即停；temp 只暂存兜底，全档无完整才交 temp。
/// fetch 由调用方注入，方便单测钉死口径。
pub async fn run_ladder<F, Fut>(requested: &str, mut fetch: F) -> Option<Chain>
where
    F: FnMut(&'static str) -> Fut,
    Fut: std::future::Future<Output = Option<Chain>>,
{
    let mut temp: Option<Chain> = None;
    for q in ladder(requested) {
        if let Some(chain) = fetch(q).await {
            if chain.trial {
                temp.get_or_insert(chain);
            } else {
                return Some(chain);
            }
        }
    }
    temp
}

// ---------- 探测缓存与失败冷却 ----------

#[derive(Default)]
pub struct ProbeCache {
    /// (songid, quality) -> 冷却到期时刻：刚失败的档短时间内不重打，护账号。
    cooldown: HashMap<(String, &'static str), Instant>,
    /// songid -> (最高完整档, 记录时刻)：探测结果缓存，TTL 内跳过注定更高的档。
    best: HashMap<String, (&'static str, Instant)>,
}

const COOLDOWN: Duration = Duration::from_secs(45);
const PROBE_TTL: Duration = Duration::from_secs(600);

impl ProbeCache {
    pub fn cooling(&self, id: &str, q: &'static str) -> bool {
        self.cooldown
            .get(&(id.to_string(), q))
            .is_some_and(|t| *t > Instant::now())
    }
    pub fn mark_fail(&mut self, id: &str, q: &'static str) {
        self.cooldown
            .insert((id.to_string(), q), Instant::now() + COOLDOWN);
    }
    pub fn mark_best(&mut self, id: &str, qual: &'static str) {
        self.best.insert(id.to_string(), (qual, Instant::now()));
    }
    /// 探测缓存说最高只能到 best 时，梯子里高于 best 的档跳过。
    pub fn skip_above_best(&self, id: &str, q: &str) -> bool {
        let rank = |s: &str| match s {
            "master" => 4,
            "flac24bit" => 3,
            "flac" => 2,
            "320k" => 1,
            _ => 0,
        };
        match self.best.get(id) {
            Some((best, at)) if at.elapsed() < PROBE_TTL => rank(q) > rank(best),
            _ => false,
        }
    }
}

// ---------- 扫码登录 + cookie 保活状态机（自有实现） ----------

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthState {
    Idle,
    WaitingScan,
    WaitingConfirm,
    Authorized,
    Expired,
    Failed,
}

pub struct Auth {
    pub state: AuthState,
    pub unikey: Option<String>,
    pub cookie: Option<String>,
    pub cookie_source: &'static str,
    pub last_refresh: Option<Instant>,
}

fn cookie_file() -> String {
    std::env::var("WY_COOKIE_FILE").ok().filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/opt/yieyu-music-rust-api/wy_cookie.txt".to_string())
}

impl Auth {
    fn new() -> Self {
        // 加载顺序：完整登录态（含 MUSIC_U）优先，残缺的排后面。
        // 环境变量里若留着旧残缺 cookie，不能盖掉扫码落盘的完整登录态。
        let candidates: [(&'static str, Option<String>); 3] = [
            ("env", std::env::var("WY_COOKIE").ok().filter(|v| !v.is_empty())),
            ("wy_file", std::fs::read_to_string(cookie_file()).ok()
                .map(|v| v.trim().to_string()).filter(|v| !v.is_empty())),
            ("platform", load_platform_cookie("netease")),
        ];
        let (cookie_source, cookie) = pick_complete_cookie(candidates);
        Self {
            // 残缺 cookie（无 MUSIC_U）不算授权，免得假登录态骗人。
            state: if has_music_u(cookie.as_deref()) {
                AuthState::Authorized
            } else {
                AuthState::Idle
            },
            unikey: None,
            cookie,
            cookie_source,
            last_refresh: None,
        }
    }
}


// ---------- QQ 扫码登录 + cookie 保活（自有实现） ----------
// QQ 匿名 vkey 被拒（purl 空，实测），免费歌也要登录态。ptlogin 扫码拿 cookie
// 持久化 600 文件，重启不丢；保活靠定期带 cookie 打 vkey 探活，失效如实标 Failed。

pub struct QqAuth {
    pub state: AuthState,
    pub qrsig: Option<String>,
    pub cookie: Option<String>,
    pub uin: Option<String>,
}

fn qq_cookie_file() -> Option<String> {
    std::env::var("QQ_COOKIE_FILE").ok().filter(|s| !s.is_empty())
}

impl QqAuth {
    fn new() -> Self {
        let cookie = std::env::var("QQ_COOKIE").ok().filter(|s| !s.is_empty())
            .or_else(|| qq_cookie_file().and_then(|p| std::fs::read_to_string(p).ok())
                .map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
        let uin = cookie.as_deref().and_then(|c| cookie_value(c, "uin"))
            .map(|u| u.trim_start_matches('o').trim_start_matches('0').to_string());
        Self { state: if cookie.is_some() { AuthState::Authorized } else { AuthState::Idle },
               qrsig: None, cookie, uin }
    }
}

pub fn cookie_value(cookie: &str, name: &str) -> Option<String> {
    cookie.split(';').filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
}

/// 网易登录态真伪只看 MUSIC_U：有它才有账号权益，别的 cookie 只是指纹。
pub fn has_music_u(cookie: Option<&str>) -> bool {
    cookie.and_then(|c| cookie_value(c, "MUSIC_U")).is_some_and(|v| !v.trim().is_empty())
}

/// 候选里先挑含 MUSIC_U 的完整登录态，没有才退回第一个非空的。
pub fn pick_complete_cookie<const N: usize>(
    candidates: [(&'static str, Option<String>); N],
) -> (&'static str, Option<String>) {
    let mut fallback: (&'static str, Option<String>) = ("none", None);
    for (source, cookie) in candidates {
        if has_music_u(cookie.as_deref()) { return (source, cookie); }
        if fallback.1.is_none() && cookie.is_some() { fallback = (source, cookie); }
    }
    fallback
}

/// cookie 键名清单（只记键名不记值），诊断登录态残缺用。
pub fn cookie_keys(cookie: Option<&str>) -> Vec<String> {
    cookie.map(|c| c.split(';').filter_map(|kv| kv.trim().split_once('='))
        .map(|(k, _)| k.trim().to_string()).filter(|k| !k.is_empty()).collect())
        .unwrap_or_default()
}

/// 合并 Set-Cookie 头与 803 响应体 cookie 字段。
/// 响应体形态：MUSIC_U=x; Max-Age=..; Path=/;;__csrf=y; Max-Age=..;;
/// 属性段（Max-Age/Path/Expires 等）跳过，同名后到覆盖先到，响应体最后合并所以它赢。
pub fn merge_cookie_pairs(set_cookies: &[String], body_cookie: Option<&str>) -> String {
    let mut pairs: Vec<(String, String)> = vec![];
    let mut push = |pairs: &mut Vec<(String, String)>, text: &str| {
        for seg in text.split(';') {
            let Some((k, v)) = seg.trim().split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim());
            if k.is_empty() || v.is_empty() || k.contains(char::is_whitespace) { continue; }
            if matches!(k.to_ascii_lowercase().as_str(),
                "max-age" | "expires" | "path" | "domain" | "secure" | "httponly"
                | "samesite" | "priority" | "partitioned") { continue; }
            match pairs.iter_mut().find(|(name, _)| name == k) {
                Some(slot) => slot.1 = v.to_string(),
                None => pairs.push((k.to_string(), v.to_string())),
            }
        }
    };
    for h in set_cookies { push(&mut pairs, h); }
    if let Some(b) = body_cookie { push(&mut pairs, b); }
    pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ")
}

/// weapi csrf 必须跟 cookie 里 __csrf 对上，写死空串会被按无权益降级。
pub fn csrf_of(cookie: Option<&str>) -> String {
    cookie.and_then(|c| cookie_value(c, "__csrf")).unwrap_or_default()
}

fn url_encode_component(text: &str) -> String {
    text.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect()
}

/// ptlogin ptqrtoken：hash33(qrsig)，公开算法事实自有实现。
pub fn ptqrtoken(qrsig: &str) -> i64 {
    let mut e: i64 = 0;
    for c in qrsig.bytes() { e += (e << 5) + c as i64; }
    e & 0x7fff_ffff
}

fn save_cookie_file(path: &str, cookie: &str) -> bool {
    // 原子落盘：先写同目录临时文件再改名，重启/断电不留半截 cookie。
    let tmp = format!("{path}.tmp");
    if std::fs::write(&tmp, cookie).is_err() { return false; }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path).is_ok()
}

// ---------- 金标 CDK(authst) 填一次永久用 ----------
// 夜雨自己的 CDK：环境变量 GOLDEN_GATEWAY_KEY 优先，其次 GOLDEN_CDK_FILE 文件，
// 缺省 /opt/yieyu-music-rust-api/golden_cdk.txt（600）。填入页/admin 接口落同一文件，
// 重启自动加载，值永不进日志/响应，只回 has_cdk。
fn golden_cdk_file() -> String {
    std::env::var("GOLDEN_CDK_FILE").ok().filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/opt/yieyu-music-rust-api/golden_cdk.txt".to_string())
}
fn load_golden_cdk() -> Option<String> {
    std::env::var("GOLDEN_GATEWAY_KEY").ok().filter(|s| !s.is_empty())
        .or_else(|| std::fs::read_to_string(golden_cdk_file()).ok()
            .map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
}

// ---------- 配置文件注入 cookie（对齐金标网关机制，不扫码） ----------
// 服务端配置位挂自有账号 cookie：环境变量 {XX}_COOKIE 优先，其次
// {XX}_COOKIE_FILE 文件，缺省 /opt/yieyu-music-rust-api/{platform}_cookie.txt（600）。
// 面板填 cookie 入口走 admin 接口落同一文件，值永不进日志/响应。
pub const COOKIE_PLATFORMS: [&str; 6] = ["netease", "kuwo", "kugou", "migu", "bilibili", "qq"];
fn cookie_env_prefix(platform: &str) -> Option<&'static str> {
    match platform {
        "netease" => Some("WY"), "qq" => Some("QQ"), "kugou" => Some("KG"),
        "kuwo" => Some("KW"), "migu" => Some("MG"), "bilibili" => Some("BI"),
        _ => None,
    }
}
fn platform_cookie_file(platform: &str) -> Option<String> {
    let prefix = cookie_env_prefix(platform)?;
    std::env::var(format!("{prefix}_COOKIE_FILE")).ok().filter(|s| !s.is_empty())
        .or_else(|| Some(format!("/opt/yieyu-music-rust-api/{platform}_cookie.txt")))
}
fn load_platform_cookie(platform: &str) -> Option<String> {
    let prefix = cookie_env_prefix(platform)?;
    // 环境变量残缺、文件完整时文件赢，反之亦然：完整登录态优先。
    pick_complete_cookie([
        ("env", std::env::var(format!("{prefix}_COOKIE")).ok().filter(|s| !s.is_empty())),
        ("file", platform_cookie_file(platform)
            .and_then(|f| std::fs::read_to_string(f).ok())
            .map(|s| s.trim().to_string()).filter(|s| !s.is_empty())),
    ]).1
}

// ---------- 歌曲真实字节永久存储（只服务端，不淘汰） ----------
// 解析拿到完整链后后台下载全字节落盘永久保存；重播直接回服务器存储地址，
// 没 VIP/直链过期也能播。试听/占位链不存，字节数对不上不落盘。
// 不封顶、不按最久没播淘汰，只受服务器剩余存储限制；旧 song-cache 目录兼容不丢已存歌曲。

#[derive(Clone, Serialize, Deserialize)]
struct CacheMeta {
    platform: String,
    track_id: String,
    quality: String,
    bytes: i64,
    content_type: String,
    title: String,
    last_access: i64,
}

pub struct SongCache {
    dir: String,
    max_bytes: i64,
    hits: Mutex<u64>,
    downloading: Mutex<std::collections::HashSet<String>>,
}

impl SongCache {
    fn new() -> Self {
        let dir = std::env::var("SONG_CACHE_DIR").ok().filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/opt/yieyu-music-rust-api/song-cache".to_string());
        let _ = std::fs::create_dir_all(&dir);
        // 永久存不封顶：max_bytes=0 表示无上限，状态接口照此回报。
        let max_bytes = 0;
        Self { dir, max_bytes, hits: Mutex::new(0), downloading: Mutex::new(Default::default()) }
    }
    fn id(platform: &str, track_id: &str, internal_quality: &str) -> String {
        sha256_hex(format!("{platform}:{track_id}:{internal_quality}").as_bytes())
    }
    fn bin_path(&self, id: &str) -> String { format!("{}/{id}.bin", self.dir) }
    fn meta_path(&self, id: &str) -> String { format!("{}/{id}.json", self.dir) }
    fn lookup(&self, id: &str) -> Option<CacheMeta> {
        let meta: CacheMeta = serde_json::from_str(
            &std::fs::read_to_string(self.meta_path(id)).ok()?).ok()?;
        let len = std::fs::metadata(self.bin_path(id)).ok()?.len() as i64;
        if meta.bytes <= 0 || len != meta.bytes { return None; }
        Some(meta)
    }
    fn touch(&self, id: &str, meta: &CacheMeta) {
        let mut m = meta.clone();
        m.last_access = now_secs();
        if let Ok(t) = serde_json::to_string(&m) { save_cookie_file(&self.meta_path(id), &t); }
    }
    fn entries(&self) -> Vec<(String, CacheMeta)> {
        let mut out = vec![];
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if let Some(id) = name.strip_suffix(".json") {
                    if let Some(m) = self.lookup(id) { out.push((id.to_string(), m)); }
                }
            }
        }
        out
    }
    async fn stats(&self) -> (usize, i64, u64) {
        let entries = self.entries();
        (entries.len(), entries.iter().map(|(_, m)| m.bytes).sum(), *self.hits.lock().await)
    }
}

/// 永久存：无论总量多大都不淘汰任何已存歌曲。纯函数方便单测锁死这条。
pub fn evict_plan(_entries: Vec<(String, i64, i64)>, _max_bytes: i64, _keep_id: &str) -> Vec<String> {
    vec![]
}

/// Range 头解析：bytes=start-end / start- / -suffix。回闭区间。
pub fn parse_range(header: &str, total: u64) -> Option<(u64, u64)> {
    let spec = header.trim().strip_prefix("bytes=")?.split(',').next()?.trim();
    let (a, b) = spec.split_once('-')?;
    if total == 0 { return None; }
    if a.is_empty() {
        let suffix: u64 = b.parse().ok()?;
        if suffix == 0 { return None; }
        return Some((total.saturating_sub(suffix), total - 1));
    }
    let start: u64 = a.parse().ok()?;
    if start >= total { return None; }
    let end = if b.is_empty() { total - 1 } else { b.parse::<u64>().ok()?.min(total - 1) };
    if end < start { return None; }
    Some((start, end))
}

// ---------- 服务 ----------

pub struct App {
    http: reqwest::Client,
    auth: Mutex<Auth>,
    qq: Mutex<QqAuth>,
    cookies: Mutex<HashMap<String, String>>,
    probe: Mutex<ProbeCache>,
    public_token: Option<String>,
    /// 软件内置公开密钥：只放行解析，不放行管理/扫码（主密钥仍唯一）。
    app_token: Option<String>,
    /// 金标网关上游（LX 协议）：原平台没完整链时走它取链，地址/卡密只存服务器配置。
    golden_base: Option<String>,
    golden_key: Mutex<Option<String>>,
    /// 服务内限流：公网直达形态，鉴权+限流都在服务内，不套代理转发。
    rate: Mutex<HashMap<String, (Instant, u32)>>,
    rate_per_minute: u32,
    /// 缓存签名短链密钥：环境变量优先，缺省每启动随机（短链2小时，重启失效可接受）。
    sign_secret: String,
    /// 缓存拉流全局并发帽32；每把客人钥匙并发在 stream_counts 里单独帽2。
    stream_sem: Arc<tokio::sync::Semaphore>,
    stream_counts: Arc<Mutex<HashMap<String, u32>>>,
    started: Instant,
    stats: Mutex<Stats>,
    logs: Mutex<Vec<LogEntry>>,
    keys: Mutex<Vec<ApiKey>>,
    cache: SongCache,
}

impl App {
    async fn platform_cookie(&self, platform: &str) -> Option<String> {
        self.cookies.lock().await.get(platform).cloned()
    }
    /// 限流键是钥匙id（不是明文钥匙），上限用这把钥匙自己的额度。
    async fn allow(&self, kid: &str, limit: u32) -> bool {
        let mut rate = self.rate.lock().await;
        let entry = rate
            .entry(kid.to_string())
            .or_insert((Instant::now(), 0));
        if entry.0.elapsed() >= Duration::from_secs(60) {
            *entry = (Instant::now(), 0);
        }
        entry.1 += 1;
        entry.1 <= limit.max(1)
    }
}

// ---------- 夜雨自有协议 v1（路径/参数/响应/音质词/错误码全自有） ----------

#[derive(Deserialize)]
struct ResolveReq {
    platform: String,
    track_id: String,
    quality: String,
    duration_seconds: Option<i64>,
    /// 跨源补链线索：原平台拿不到完整链时按歌名+歌手去别家找同曲。
    title: Option<String>,
    artist: Option<String>,
}

#[derive(Serialize)]
struct StreamOut {
    url: String,
    quality: String,
    trial: bool,
    expires_in_seconds: i64,
    bytes: i64,
    /// 直链需要的请求头（如 B站 CDN 的 Referer，缺了 403）；跨源补到 B站时也带。
    #[serde(skip_serializing_if = "std::collections::HashMap::is_empty")]
    headers: std::collections::HashMap<String, String>,
}

#[derive(Serialize)]
struct ErrorOut {
    code: &'static str,
    message: String,
}

#[derive(Serialize)]
struct Envelope {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<StreamOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ErrorOut>,
    /// 失败诊断：每档上游 code/是否给链/level，不含 cookie 与链本体。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    detail: Vec<String>,
}

fn fail(status: StatusCode, code: &'static str, message: &str) -> (StatusCode, Envelope) {
    (
        status,
        Envelope {
            ok: false,
            stream: None,
            error: Some(ErrorOut {
                code,
                message: message.to_string(),
            }),
            detail: vec![],
        },
    )
}

/// 自有音质词 -> 内部梯子档。studio 母带 / lossless 无损 / high 高品 / standard 标准。
fn own_quality(q: &str) -> Option<&'static str> {
    match q {
        "studio" => Some("master"),
        "lossless" => Some("flac"),
        "high" => Some("320k"),
        "standard" => Some("128k"),
        _ => None,
    }
}

/// 内部档 -> 自有音质词报档，不冒充。
fn own_quality_name(internal: &str) -> &'static str {
    match internal {
        "master" => "studio",
        "flac24bit" | "flac" => "lossless",
        "320k" => "high",
        _ => "standard",
    }
}

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/120 Safari/537.36";

// 官方 weapi 请求形态（公开协议事实，自有实现）：裸 GET /api/... 匿名被回空链，
// 必须 POST /weapi/... 带 params/encSecKey 双层 AES-CBC 加密 + 客户端指纹 cookie。
// 固定 secret 的 encSecKey 预计算写死，服务端只验能解出 secret，不要求每次随机。
const WEAPI_PRESET: &[u8; 16] = b"0CoJUm6Qyw8W8jud";
const WEAPI_SECRET: &[u8; 16] = b"YieyuRustApi2026";
const WEAPI_IV: &[u8; 16] = b"0102030405060708";
const WEAPI_ENC_SEC_KEY: &str = "9305ce3b0e3ba76cc69ea6fcf314cb290255b5885f757a2db3b340ce5a88d4acc17fd5416a5ab6cc4021d9607b581ed274130f0c52d4daa6b6801e4ad03ffcb7f9052740805ebdd616c67561bc2d04945b0624ff8790ad12d38811f8cf73b3a7e64c5502583e65c61cf257d9d02d2542ac92e6062f3073b73b1ed8e7b1a57971";
/// 客户端指纹：缺了官方接口回 code200 但 url=null。
const FINGERPRINT: &str = "os=pc; appver=2.10.11.201538; osver=10.0.19041.1415; channel=netease; WNMCID=yieyu.1700000000000.01.0; deviceId=yieyu-rust-api; _ntes_nuid=0123456789abcdef0123456789abcdef; NMTID=00yieyu;";

fn aes_cbc_b64(data: &[u8], key: &[u8; 16]) -> String {
    use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
    use base64::Engine;
    let enc = cbc::Encryptor::<aes::Aes128>::new(key.into(), WEAPI_IV.into());
    base64::engine::general_purpose::STANDARD.encode(enc.encrypt_padded_vec_mut::<Pkcs7>(data))
}

fn weapi_params(payload: &serde_json::Value) -> String {
    let once = aes_cbc_b64(payload.to_string().as_bytes(), WEAPI_PRESET);
    aes_cbc_b64(once.as_bytes(), WEAPI_SECRET)
}

impl App {
    /// 公网直达鉴权：设了 PUBLIC_TOKEN 时所有业务接口都要带对 key，扫码接口也不例外。
    fn token_ok(&self, key: Option<&str>) -> bool {
        self.public_token
            .as_deref()
            .is_none_or(|token| key == Some(token))
    }

    async fn cookie(&self) -> Option<String> {
        self.auth.lock().await.cookie.clone()
    }

    /// 单档取链：官方 v1 level 接口。回 (链, 诊断)，诊断不含 cookie/链本体。
    async fn fetch_tier(&self, id: &str, quality: &'static str) -> (Option<Chain>, String) {
        let encode = if matches!(quality, "master" | "flac") {
            "flac"
        } else {
            "aac"
        };
        let user_cookie = self.cookie().await;
        let has_cookie = user_cookie.is_some();
        let music_u = has_music_u(user_cookie.as_deref());
        let csrf = csrf_of(user_cookie.as_deref());
        let payload = serde_json::json!({
            "ids": format!("[{id}]"),
            "level": wy_level(quality),
            "encodeType": encode,
            "csrf_token": csrf,
        });
        let form = [
            ("params", weapi_params(&payload)),
            ("encSecKey", WEAPI_ENC_SEC_KEY.to_string()),
        ];
        let cookie = match &user_cookie {
            Some(c) => format!("{FINGERPRINT} {c}"),
            None => FINGERPRINT.to_string(),
        };
        let req = self
            .http
            .post(format!("https://music.163.com/weapi/song/enhance/player/url/v1?csrf_token={}", url_encode_component(&csrf)))
            .header("User-Agent", UA)
            .header("Referer", "https://music.163.com/")
            .header("Cookie", cookie)
            .form(&form);
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => return (None, format!("{quality}:net_err cookie={has_cookie} music_u={music_u} {e}")),
        };
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let body: serde_json::Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => {
                return (
                    None,
                    format!("{quality}:http={status} body_len={} cookie={has_cookie} music_u={music_u}", text.len()),
                )
            }
        };
        let code = body.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
        let Some(item) = body.get("data").and_then(|d| d.get(0)) else {
            return (None, format!("{quality}:http={status} code={code} no_data cookie={has_cookie} music_u={music_u}"));
        };
        let link = item.get("url").and_then(|v| v.as_str()).unwrap_or("");
        if !link.starts_with("http") {
            let fee = item.get("fee").and_then(|v| v.as_i64()).unwrap_or(-1);
            let item_code = item.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
            let cannot = item
                .get("freeTrialPrivilege")
                .and_then(|v| v.get("cannotListenReason"))
                .and_then(|v| v.as_i64())
                .unwrap_or(-1);
            return (
                None,
                format!("{quality}:http={status} code={code} item={item_code} cannot={cannot} url=null fee={fee} cookie={has_cookie} music_u={music_u}"),
            );
        }
        let level = item.get("level").and_then(|v| v.as_str()).unwrap_or("");
        let br = item.get("br").and_then(|v| v.as_i64()).unwrap_or(0);
        let ty = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
        (Some(Chain {
            url: link.to_string(),
            qual: actual_quality(level, br, ty, quality),
            trial: item
                .get("freeTrialInfo")
                .is_some_and(|v| !v.is_null()),
            expi: item.get("expi").and_then(|v| v.as_i64()).unwrap_or(0),
            size: item.get("size").and_then(|v| v.as_i64()).unwrap_or(0),
        }), format!("{quality}:http={status} code={code} url=ok cookie={has_cookie} music_u={music_u}"))
    }


    /// 酷我单档取链：官方 anti.s convert_url3（公开接口事实，自有实现）。
    /// format=mp3&br=320kmp3 形态实测；flac 档 format=flac&br=2000kflac。
    /// 拿到链后 Range 探总大小，按大小/曲长报真实档，防静默降档冒充。
    async fn fetch_tier_kuwo(
        &self,
        id: &str,
        quality: &'static str,
        duration: Option<i64>,
    ) -> (Option<Chain>, String) {
        let (format, br) = match quality {
            "master" | "flac" => ("flac", "2000kflac"),
            "320k" => ("mp3", "320kmp3"),
            _ => ("mp3", "128kmp3"),
        };
        let id = id.trim_start_matches("MUSIC_");
        let url = format!(
            "http://antiserver.kuwo.cn/anti.s?type=convert_url3&rid=MUSIC_{id}&format={format}&br={br}&response=url"
        );
        let mut req = self.http.get(&url).header("User-Agent", UA).header("Referer", "https://www.kuwo.cn/");
        if let Some(c) = self.platform_cookie("kuwo").await { req = req.header("Cookie", c); }
        let resp = req.send().await;
        let resp = match resp {
            Ok(r) => r,
            Err(e) => return (None, format!("kuwo {quality}:net_err {e}")),
        };
        let status = resp.status().as_u16();
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        let code = body.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
        let link = body.get("url").and_then(|v| v.as_str()).unwrap_or("");
        if code != 200 || !link.starts_with("http") {
            return (None, format!("kuwo {quality}:http={status} code={code} url=null"));
        }
        let size = self.probe_size(link).await;
        if size == 0 {
            // 探不到总大小就不交链：占位/试听片段冒充完整的口子堵死。
            return (None, format!("kuwo {quality}:http={status} code={code} size_unknown"));
        }
        if size < 512 * 1024 {
            return (None, format!("kuwo {quality}:http={status} code={code} placeholder bytes={size}"));
        }
        let qual = kuwo_actual_quality(link, size, duration, quality);
        (
            Some(Chain {
                url: link.to_string(),
                qual,
                trial: false,
                expi: 0,
                size,
            }),
            format!("kuwo {quality}:http={status} code={code} url=ok bytes={size} actual={qual}"),
        )
    }

    /// Range 探总大小：206 的 Content-Range 尾数就是全长，实拉 1 字节不费流量。
    async fn probe_size(&self, url: &str) -> i64 {
        self.probe_size_ref(url, "https://www.kuwo.cn/").await
    }

    async fn probe_size_ref(&self, url: &str, referer: &str) -> i64 {
        // 酷我 CDN https 在 rustls 下连不上（实测），探大小走 http 同路径，链本体仍交 https。
        // B站 CDN 必须带 Referer 才给字节（无头 403 实测），探大小同带。
        let probe_url = if referer.contains("bilibili") || referer.contains("y.qq.com") {
            url.to_string()
        } else {
            url.replacen("https://", "http://", 1)
        };
        let resp = self
            .http
            .get(&probe_url)
            .header("User-Agent", UA)
            .header("Referer", referer)
            .header("Range", "bytes=0-0")
            .send()
            .await;
        let Ok(resp) = resp else { return 0 };
        if let Some(range) = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
        {
            if let Some(total) = range.rsplit('/').next() {
                if let Ok(n) = total.parse::<i64>() {
                    return n;
                }
            }
        }
        resp.content_length().map(|n| n as i64).unwrap_or(0)
    }

    /// 酷狗取链：官方 getdata 形态（公开接口事实，自有实现，与咱 Go 自有版同形态）。
    /// track_id 形如 hash 或 hash|album_id，hash 本身定档；报档按 bitrate/大小算，不冒充。
    /// playInfo 免费档优先少触发风控，没链才退 getdata。海外出口两路都被风控/限频，
    /// 北京出口验真字节。探不到总大小或占位片段不交链。
    async fn fetch_kugou(&self, id: &str, duration: Option<i64>) -> (Option<Chain>, String) {
        let (hash, album) = match id.split_once('|') {
            Some((h, a)) => (h.trim().to_lowercase(), a.trim().to_string()),
            None => (id.trim().to_lowercase(), "0".to_string()),
        };
        // playInfo 优先：免费形态少触发风控，拿到完整链即停，不再打 getdata。
        let url = format!("https://m.kugou.com/app/i/getSongInfo.php?cmd=playInfo&hash={hash}");
        let mut diag = String::new();
        let mut req = self.http.get(&url).header("User-Agent", UA).header("Referer", "https://www.kugou.com/");
        if let Some(c) = self.platform_cookie("kugou").await { req = req.header("Cookie", c); }
        if let Ok(resp) = req.send().await {
            let status = resp.status().as_u16();
            let body: serde_json::Value = resp.json().await.unwrap_or_default();
            let st = body.get("status").and_then(|v| v.as_i64()).unwrap_or(0);
            let err = body.get("errcode").and_then(|v| v.as_i64()).unwrap_or(0);
            let link = ["url", "backup_url"].iter().filter_map(|k| body.get(k).and_then(|v| v.as_str())).find(|s| s.starts_with("http")).unwrap_or("").to_string();
            if st == 1 && !link.is_empty() {
                let bitrate = body.get("bitRate").and_then(|v| v.as_i64()).unwrap_or(0);
                let mut size = body.get("fileSize").and_then(|v| v.as_i64()).unwrap_or(0);
                if size == 0 { size = self.probe_size(&link).await; }
                if size >= 512 * 1024 {
                    let qual = kugou_actual_quality(&link, bitrate, size, duration);
                    return (Some(Chain { url: link, qual, trial: false, expi: 0, size }),
                        format!("kugou playInfo:http={status} status=1 url=ok bytes={size} actual={qual}"));
                }
                diag = format!("kugou playInfo:http={status} status=1 placeholder bytes={size}");
            } else {
                diag = format!("kugou playInfo:http={status} status={st} err={err} url=null");
            }
        } else {
            diag = "kugou playInfo:net_err".to_string();
        }
        // getdata 兜底：playInfo 没链才打，少触发 SSA 风控。
        let url = format!("https://www.kugou.com/yy/index.php?r=play/getdata&hash={hash}&album_id={album}&mid=1&platid=4&dfid=-");
        let mut req = self.http.get(&url).header("User-Agent", UA).header("Referer", "https://www.kugou.com/");
        if let Some(c) = self.platform_cookie("kugou").await { req = req.header("Cookie", c); }
        let resp = req.send().await;
        let Ok(resp) = resp else { return (None, format!("{diag}; kugou getdata:net_err")); };
        let status = resp.status().as_u16();
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        let st = body.get("status").and_then(|v| v.as_i64()).unwrap_or(0);
        let err = body.get("err_code").and_then(|v| v.as_i64()).unwrap_or(0);
        let data = body.get("data").cloned().unwrap_or_default();
        let link = ["play_url", "play_backup_url"].iter().filter_map(|k| data.get(k).and_then(|v| v.as_str())).find(|s| s.starts_with("http")).unwrap_or("").to_string();
        if st != 1 || link.is_empty() {
            return (None, format!("{diag}; kugou getdata:http={status} status={st} err={err} url=null"));
        }
        let bitrate = data.get("bitrate").and_then(|v| v.as_i64()).unwrap_or(0);
        let size = self.probe_size(&link).await;
        if size < 512 * 1024 {
            return (None, format!("{diag}; kugou getdata:http={status} status=1 placeholder bytes={size}"));
        }
        let qual = kugou_actual_quality(&link, bitrate, size, duration);
        (Some(Chain { url: link, qual, trial: false, expi: 0, size }),
            format!("{diag}; kugou getdata:http={status} status=1 url=ok bytes={size} actual={qual}"))
    }


    /// 咪咕取链：官方 pc/listen 形态（公开接口事实，自有实现，与咱 Go 自有版同形态）。
    /// track_id 形如 copyrightId|contentId；toneFlag SQ 无损/HQ 320k/PQ 128k 免费，
    /// 按梯子逐档试、完整首链即停。海外出口 cannotCode=440001 地区拦截，北京出口验真字节。咪咕 https 在 rustls 下连不上（实测 net_err），接口走 http 同形态，链本体照常交。
    /// 探不到总大小或占位片段不交链，报档按大小/曲长算不冒充。
    async fn fetch_migu(&self, id: &str, requested: &str, duration: Option<i64>) -> (Option<Chain>, Vec<String>) {
        let (copyright, content) = match id.split_once('|') {
            Some((a, b)) => (a.trim().to_string(), b.trim().to_string()),
            None => (id.trim().to_string(), String::new()),
        };
        let mut detail = vec![];
        for q in ladder(requested) {
            let tone = migu_tone(q);
            if detail.iter().any(|d: &String| d.contains(&format!("tone={tone}"))) { continue; }
            let url = format!(
                "http://app.c.nf.migu.cn/MIGUM3.0/strategy/pc/listen/v1.0?resourceType=2&copyrightId={copyright}&contentId={content}&toneFlag={tone}"
            );
            let mut req = self.http.get(&url)
                .header("User-Agent", UA)
                .header("Referer", "https://music.migu.cn/")
                .header("appid", "h5").header("channel", "014X031")
                .header("subchannel", "014X031").header("platform", "H5")
                .header("ua", "Android_migu").header("version", "6.8.8");
            if let Some(c) = self.platform_cookie("migu").await { req = req.header("Cookie", c); }
            let resp = req.send().await;
            let resp = match resp { Ok(r) => r, Err(e) => { detail.push(format!("migu tone={tone}:net_err {e}")); continue; } };
            let status = resp.status().as_u16();
            let body: serde_json::Value = resp.json().await.unwrap_or_default();
            let data = body.get("data").cloned().unwrap_or_default();
            let cannot = data.get("cannotCode").and_then(|v| v.as_str()).unwrap_or("");
            let link = find_audio_url(&data);
            if link.is_empty() {
                detail.push(format!("migu tone={tone}:http={status} cannot={cannot} url=null"));
                continue;
            }
            let size = self.probe_size(&link).await;
            if size < 512 * 1024 {
                detail.push(format!("migu tone={tone}:http={status} placeholder bytes={size}"));
                continue;
            }
            let qual = migu_actual_quality(&link, size, duration, q);
            detail.push(format!("migu tone={tone}:http={status} url=ok bytes={size} actual={qual}"));
            return (Some(Chain { url: link, qual, trial: false, expi: 0, size }), detail);
        }
        (None, detail)
    }

    /// B站取链：官方 pagelist+playurl dash 形态（公开接口事实，自有实现）。
    /// track_id 形如 BVxxxx 或 BVxxxx|cid；匿名 dash 音频最高约 204kbps，
    /// 按 bandwidth 选档、报档不冒充。CDN 拉流必须带 Referer: https://www.bilibili.com/
    /// （无头 403 实测），播放端对齐咱协议时带上。探不到总大小或占位片段不交链。
    async fn fetch_bilibili(&self, id: &str, requested: &str, duration: Option<i64>) -> (Option<Chain>, Vec<String>) {
        let (bvid, cid_given) = match id.split_once('|') {
            Some((a, b)) => (a.trim().to_string(), b.trim().parse::<i64>().ok()),
            None => (id.trim().to_string(), None),
        };
        let mut detail = vec![];
        let mut dur = duration;
        let cid = match cid_given {
            Some(c) => c,
            None => {
                let url = format!("https://api.bilibili.cn/x/player/pagelist?bvid={bvid}");
                let mut req = self.http.get(&url).header("User-Agent", UA).header("Referer", "https://www.bilibili.com/");
                if let Some(c) = self.platform_cookie("bilibili").await { req = req.header("Cookie", c); }
                let resp = req.send().await;
                let resp = match resp { Ok(r) => r, Err(e) => { detail.push(format!("bilibili pagelist:net_err {e}")); return (None, detail); } };
                let status = resp.status().as_u16();
                let body: serde_json::Value = resp.json().await.unwrap_or_default();
                let code = body.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
                let first = body.get("data").and_then(|d| d.get(0)).cloned().unwrap_or_default();
                if dur.is_none() {
                    dur = first.get("duration").and_then(|v| v.as_i64());
                }
                match first.get("cid").and_then(|v| v.as_i64()) {
                    Some(c) => { detail.push(format!("bilibili pagelist:http={status} code={code} cid=ok")); c }
                    None => { detail.push(format!("bilibili pagelist:http={status} code={code} cid=null")); return (None, detail); }
                }
            }
        };
        let url = format!("https://api.bilibili.cn/x/player/playurl?bvid={bvid}&cid={cid}&fnval=16&fourk=1");
        let mut req = self.http.get(&url).header("User-Agent", UA).header("Referer", "https://www.bilibili.com/");
        if let Some(c) = self.platform_cookie("bilibili").await { req = req.header("Cookie", c); }
        let resp = req.send().await;
        let resp = match resp { Ok(r) => r, Err(e) => { detail.push(format!("bilibili playurl:net_err {e}")); return (None, detail); } };
        let status = resp.status().as_u16();
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        let code = body.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
        let audios = body.get("data").and_then(|d| d.get("dash")).and_then(|d| d.get("audio"))
            .and_then(|a| a.as_array()).cloned().unwrap_or_default();
        let mut tracks: Vec<(i64, String)> = audios.iter().filter_map(|a| {
            let bw = a.get("bandwidth").and_then(|v| v.as_i64()).unwrap_or(0);
            let link = a.get("baseUrl").or_else(|| a.get("base_url")).and_then(|v| v.as_str()).unwrap_or("");
            link.starts_with("http").then(|| (bw, link.to_string()))
        }).collect();
        tracks.sort_by_key(|t| t.0);
        if tracks.is_empty() {
            detail.push(format!("bilibili playurl:http={status} code={code} audio=null"));
            return (None, detail);
        }
        let cap = match requested { "128k" => 160_000, _ => i64::MAX };
        let (bw, link) = tracks.iter().rev().find(|t| t.0 <= cap).unwrap_or(&tracks[0]).clone();
        let size = self.probe_size_ref(&link, "https://www.bilibili.com/").await;
        if size < 512 * 1024 {
            detail.push(format!("bilibili playurl:http={status} code={code} placeholder bytes={size}"));
            return (None, detail);
        }
        let qual = bilibili_actual_quality(bw);
        detail.push(format!("bilibili playurl:http={status} code={code} url=ok bytes={size} bandwidth={bw} actual={qual} referer_required=true"));
        let chain = Chain { url: link, qual, trial: false, expi: 0, size };
        (Some(chain).filter(|c| complete(c, dur)), detail)
    }


    /// QQ guid 真随机：时间纳秒混哈希，不造假固定身份。
    fn qq_guid() -> String {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        format!("{}", (n ^ (n >> 32)) % 9_000_000_000 + 1_000_000_000)
    }

    /// QQ 取链：官方 musicu vkey 形态（公开接口事实，自有实现）。
    /// track_id 是 songmid；匿名 purl 空被拒，带扫码 cookie 后免费歌完整链。
    /// 文件名前缀定档 F000 无损/M800 320k/M500 128k，梯子逐档试、完整首链即停，
    /// 报档按前缀+大小/曲长算不冒充，探不到总大小或占位片段不交链。
    async fn fetch_qq(&self, id: &str, requested: &str, duration: Option<i64>) -> (Option<Chain>, Vec<String>) {
        let mid = id.trim();
        let (cookie, uin) = { let q = self.qq.lock().await; (q.cookie.clone(), q.uin.clone()) };
        let has_cookie = cookie.is_some();
        let mut detail = vec![];
        for q in ladder(requested) {
            let (prefix, ext) = match q { "master" | "flac" => ("F000", "flac"), "320k" => ("M800", "mp3"), _ => ("M500", "mp3") };
            if detail.iter().any(|d: &String| d.contains(prefix)) { continue; }
            let filename = format!("{prefix}{mid}.{ext}");
            let payload = serde_json::json!({
                "comm": {"ct": 24, "cv": 0, "uin": uin.clone().unwrap_or_else(|| "0".into())},
                "req_0": {"module": "vkey.GetVkeyServer", "method": "CgiGetVkey", "param": {
                    "guid": Self::qq_guid(), "songmid": [mid], "filename": [filename],
                    "songtype": [0], "uin": uin.clone().unwrap_or_else(|| "0".into()),
                    "loginflag": if has_cookie {1} else {0}, "platform": "20"}}
            });
            let mut req = self.http.post("https://u.y.qq.com/cgi-bin/musicu.fcg")
                .header("User-Agent", UA).header("Referer", "https://y.qq.com/").json(&payload);
            if let Some(c) = &cookie { req = req.header("Cookie", c); }
            let resp = match req.send().await { Ok(r) => r, Err(e) => { detail.push(format!("qq {prefix}:net_err cookie={has_cookie} {e}")); continue; } };
            let status = resp.status().as_u16();
            let body: serde_json::Value = resp.json().await.unwrap_or_default();
            let data = body.get("req_0").and_then(|r| r.get("data")).cloned().unwrap_or_default();
            let info = data.get("midurlinfo").and_then(|m| m.get(0)).cloned().unwrap_or_default();
            let purl = info.get("purl").and_then(|v| v.as_str()).unwrap_or("");
            if purl.is_empty() {
                detail.push(format!("qq {prefix}:http={status} purl=null cookie={has_cookie}"));
                continue;
            }
            let sip = data.get("sip").and_then(|v| v.get(0)).and_then(|v| v.as_str()).unwrap_or("https://ws.stream.qqmusic.qq.com/");
            let link = if purl.starts_with("http") { purl.to_string() } else { format!("{sip}{purl}") };
            let size = self.probe_size_ref(&link, "https://y.qq.com/").await;
            if size < 512 * 1024 {
                detail.push(format!("qq {prefix}:http={status} placeholder bytes={size} cookie={has_cookie}"));
                continue;
            }
            let qual = qq_actual_quality(prefix, size, duration);
            detail.push(format!("qq {prefix}:http={status} url=ok bytes={size} actual={qual} cookie={has_cookie}"));
            let chain = Chain { url: link, qual, trial: false, expi: 0, size };
            if complete(&chain, duration) { return (Some(chain), detail); }
        }
        (None, detail)
    }

    /// 跨源补链：原平台付费/QQ匿名/地区拿不到完整链时，按歌名+歌手+曲长
    /// 去酷我/网易找同曲严格匹配（歌名歌手对上、曲长差≤15秒），拿到完整链即停。
    async fn cross_resolve(
        &self,
        from: &str,
        from_id: &str,
        title: &str,
        artist: &str,
        requested: &str,
        duration: Option<i64>,
    ) -> (Option<Chain>, Vec<String>) {
        let mut detail = vec![];
        let query = format!("{title} {artist}");
        // 三遍：严格曲长（酷我/酷狗/网易）→ 放宽曲长同三家 → B站最后。
        // B站是 dash 分片且需 Referer，落雪/部分播放端播不动，能避就避；
        // 放宽遍仍要求歌名歌手严格对上且版本词一致（Live/伴奏等已在 same_song 拦）。
        let mut seen: Vec<String> = vec![];
        let mut cache: std::collections::HashMap<&str, Vec<(String, String, String, Option<i64>)>> =
            std::collections::HashMap::new();
        for (pass, targets) in [
            (0, &["kuwo", "kugou", "netease"][..]),
            (1, &["kuwo", "kugou", "netease"][..]),
            (2, &["bilibili"][..]),
        ] {
            for target in targets {
                if !cache.contains_key(target) {
                    let found = match *target {
                        "kuwo" => self.search_kuwo(&query).await,
                        "kugou" => self.search_kugou(&query).await,
                        "bilibili" => self.search_bilibili(title, artist).await,
                        _ => self.search_netease(&query).await,
                    };
                    cache.insert(target, found);
                }
                let cands = cache.get(target).cloned().unwrap_or_default();
                let mut tried = 0;
                for (id, name, singer, dur) in cands {
                    if tried >= 6 { break; }
                    if *target == from && id == from_id { continue; }
                    let key = format!("{target}:{id}");
                    if seen.contains(&key) { continue; }
                    let match_dur = if pass == 1 { None } else { duration };
                    if !same_song(title, artist, match_dur, &name, &singer, dur) { continue; }
                    seen.push(key);
                    tried += 1;
                    let (got, diag) = Box::pin(self.resolve(target, &id, requested, dur.or(duration))).await;
                    detail.push(format!("cross {from}->{target} pass={pass} id={id} {name}/{singer} dur={dur:?}"));
                    detail.extend(diag);
                    if let Some(chain) = got.filter(|c| !c.trial && complete(c, dur.or(duration))) {
                        return (Some(chain), detail);
                    }
                }
                detail.push(format!("cross {from}->{target} pass={pass} tried={tried} no_complete"));
            }
        }
        (None, detail)
    }

    async fn search_kuwo(&self, query: &str) -> Vec<(String, String, String, Option<i64>)> {
        let mut text = String::new();
        for pn in 0..1 {
            let url = format!(
                "http://search.kuwo.cn/r.s?all={}&ft=music&itemset=web_2013&client=kt&pn={pn}&rn=50&rformat=json&encoding=utf8",
                urlencode(query)
            );
            if let Ok(resp) = self.http.get(&url).header("User-Agent", UA)
                .header("Referer", "https://www.kuwo.cn/").send().await {
                if let Ok(t) = resp.text().await { text.push_str(&t); }
            }
        }
        // 酷我回单引号伪 JSON，按字段顺序抽取，不引正则。
        let names = extract_fields(&text, "'NAME':'");
        let artists = extract_fields(&text, "'ARTIST':'");
        let durs = extract_fields(&text, "'DURATION':'");
        let rids = extract_fields(&text, "'MUSICRID':'");
        rids.into_iter().enumerate().map(|(i, rid)| (
            rid.trim_start_matches("MUSIC_").to_string(),
            names.get(i).cloned().unwrap_or_default(),
            artists.get(i).cloned().unwrap_or_default(),
            durs.get(i).and_then(|d| d.parse().ok()),
        )).collect()
    }

    async fn search_kugou(&self, query: &str) -> Vec<(String, String, String, Option<i64>)> {
        // 酷狗搜索 https 证书域名对不上（实测），http 同形态可用。
        let url = format!(
            "http://mobilecdn.kugou.com/api/v3/search/song?format=json&keyword={}&page=1&pagesize=30&showtype=1",
            urlencode(query)
        );
        let Ok(resp) = self.http.get(&url).header("User-Agent", UA).send().await
            else { return vec![] };
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        let info = body.get("data").and_then(|d| d.get("info"))
            .and_then(|s| s.as_array()).cloned().unwrap_or_default();
        info.iter().map(|s| (
            format!("{}|{}", s.get("hash").and_then(|v| v.as_str()).unwrap_or_default(),
                s.get("album_id").map(|v| v.to_string().trim_matches('"').to_string()).unwrap_or_default()),
            s.get("songname").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
            s.get("singername").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
            s.get("duration").and_then(|v| v.as_i64()),
        )).collect()
    }

    async fn search_bilibili(&self, title: &str, artist: &str) -> Vec<(String, String, String, Option<i64>)> {
        let query = format!("{title} {artist}");
        let url = format!(
            "https://api.bilibili.cn/x/web-interface/search/type?search_type=video&keyword={}&page=1",
            urlencode(&query)
        );
        let mut body = serde_json::Value::Null;
        for _ in 0..3 {
            let Ok(resp) = self.http.get(&url).header("User-Agent", UA)
                .header("Referer", "https://www.bilibili.com/")
                .header("Cookie", "buvid3=yieyu-rust-api; b_nut=1700000000")
                .send().await else { continue };
            body = resp.json().await.unwrap_or_default();
            if body.get("code").and_then(|v| v.as_i64()) == Some(0) { break; }
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        }
        let rows = body.get("data").and_then(|d| d.get("result"))
            .and_then(|r| r.as_array()).cloned().unwrap_or_default();
        let (nt, na) = (norm(title), norm(artist.split(['/', '、', '&', ',']).next().unwrap_or(artist)));
        rows.iter().filter_map(|r| {
            let raw = r.get("title").and_then(|v| v.as_str()).unwrap_or_default()
                .replace("<em class=\"keyword\">", "").replace("</em>", "");
            let nraw = norm(&raw);
            if !nraw.contains(&nt) || (!na.is_empty() && !nraw.contains(&na)) { return None; }
            let bvid = r.get("bvid").and_then(|v| v.as_str())?.to_string();
            let dur = r.get("duration").and_then(|v| v.as_str()).and_then(|d| {
                let parts: Vec<i64> = d.split(':').filter_map(|x| x.parse().ok()).collect();
                match parts.len() { 2 => Some(parts[0] * 60 + parts[1]), 3 => Some(parts[0] * 3600 + parts[1] * 60 + parts[2]), _ => None }
            });
            Some((bvid, title.to_string(), artist.to_string(), dur))
        }).collect()
    }

    async fn search_netease(&self, query: &str) -> Vec<(String, String, String, Option<i64>)> {
        let url = format!(
            "https://music.163.com/api/cloudsearch/pc?s={}&type=1&limit=30",
            urlencode(query)
        );
        let Ok(resp) = self.http.get(&url).header("User-Agent", UA)
            .header("Referer", "https://music.163.com/").send().await else { return vec![] };
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        let songs = body.get("result").and_then(|r| r.get("songs"))
            .and_then(|s| s.as_array()).cloned().unwrap_or_default();
        songs.iter().map(|s| (
            s.get("id").map(|v| v.to_string()).unwrap_or_default(),
            s.get("name").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
            s.get("ar").and_then(|a| a.get(0)).and_then(|a| a.get("name"))
                .and_then(|v| v.as_str()).unwrap_or_default().to_string(),
            s.get("dt").and_then(|v| v.as_i64()).map(|ms| ms / 1000),
        )).collect()
    }

    async fn resolve(
        &self,
        platform: &str,
        id: &str,
        requested: &str,
        duration: Option<i64>,
    ) -> (Option<Chain>, Vec<String>) {
        let mut temp: Option<Chain> = None;
        let mut detail = vec![];
        let cache_key = format!("{platform}:{id}");
        if platform == "bilibili" {
            return self.fetch_bilibili(id, requested, duration).await;
        }
        if platform == "qq" {
            return self.fetch_qq(id, requested, duration).await;
        }
        if platform == "migu" {
            let (got, diag) = self.fetch_migu(id, requested, duration).await;
            detail.extend(diag);
            return (got.filter(|c| complete(c, duration)), detail);
        }
        if platform == "kugou" {
            // hash 本身定档，只打一次，防重复请求触发酷狗限频。
            let (got, diag) = self.fetch_kugou(id, duration).await;
            detail.push(diag);
            return (got.filter(|c| complete(c, duration)), detail);
        }
        for q in ladder(requested) {
            if platform == "kuwo" && q == "flac" && requested == "master" {
                continue;
            }
            {
                let probe = self.probe.lock().await;
                if probe.cooling(&cache_key, q) || probe.skip_above_best(&cache_key, q) {
                    continue;
                }
            }
            let (got, diag) = match platform {
                "kuwo" => self.fetch_tier_kuwo(id, q, duration).await,
                _ => self.fetch_tier(id, q).await,
            };
            detail.push(diag);
            match got {
                Some(chain) if !chain.trial && complete(&chain, duration) => {
                    self.probe.lock().await.mark_best(&cache_key, chain.qual);
                    return (Some(chain), detail);
                }
                Some(chain) => {
                    temp.get_or_insert(chain);
                }
                None => self.probe.lock().await.mark_fail(&cache_key, q),
            }
        }
        (temp, detail)
    }
}

/// 酷我报档：flac 后缀才报无损；mp3 按大小/曲长算真实码率，不冒充 320k。
pub fn kuwo_actual_quality(url: &str, size: i64, duration: Option<i64>, requested: &str) -> &'static str {
    if url.to_lowercase().contains(".flac") {
        return "flac";
    }
    match duration {
        Some(d) if d > 0 && size > 0 => {
            let kbps = size * 8 / d / 1000;
            if kbps >= 256 { "320k" } else { "128k" }
        }
        _ => match requested {
            "master" | "flac" | "320k" => "320k",
            _ => "128k",
        },
    }
}

/// 酷狗报档：flac 后缀才报无损；bitrate 优先，缺了按大小/曲长算，不冒充。
pub fn kugou_actual_quality(url: &str, bitrate_kbps: i64, size: i64, duration: Option<i64>) -> &'static str {
    if url.to_lowercase().contains(".flac") {
        return "flac";
    }
    let kbps = if bitrate_kbps > 0 {
        bitrate_kbps
    } else {
        match duration {
            Some(d) if d > 0 && size > 0 => size * 8 / d / 1000,
            _ => 0,
        }
    };
    if kbps >= 256 { "320k" } else { "128k" }
}


/// QQ 报档：F000 才报无损；M800 按大小/曲长验真 320k，验不过报 128k 不冒充。
pub fn qq_actual_quality(prefix: &str, size: i64, duration: Option<i64>) -> &'static str {
    match prefix {
        "F000" => "flac",
        "M800" => match duration {
            Some(d) if d > 0 && size * 8 / d / 1000 >= 256 => "320k",
            Some(_) => "128k",
            None => "320k",
        },
        _ => "128k",
    }
}

/// B站报档：匿名 dash 音频最高约 204kbps，够不上 320k 就报 128k，不冒充。
pub fn bilibili_actual_quality(bandwidth_bps: i64) -> &'static str {
    if bandwidth_bps >= 256_000 { "320k" } else { "128k" }
}

/// 咪咕档位词：SQ 无损/HQ 320k/PQ 128k，母带请求也只到 SQ，不冒充。
pub fn migu_tone(quality: &str) -> &'static str {
    match quality { "master" | "flac" => "SQ", "320k" => "HQ", _ => "PQ" }
}

/// 咪咕报档：flac 后缀才报无损；mp3 按大小/曲长算真实码率。
pub fn migu_actual_quality(url: &str, size: i64, duration: Option<i64>, requested: &str) -> &'static str {
    kuwo_actual_quality(url, size, duration, requested)
}

/// 递归找带 url 的音频直链（咪咕 data 结构多层嵌套）。
pub fn find_audio_url(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Object(map) => {
            for key in ["url", "playUrl", "play_url", "auditionUrl", "sqUrl", "hqUrl", "bqUrl"] {
                if let Some(u) = map.get(key).and_then(|x| x.as_str()) {
                    if u.starts_with("http") { return u.to_string(); }
                }
            }
            for val in map.values() {
                let got = find_audio_url(val);
                if !got.is_empty() { return got; }
            }
            String::new()
        }
        serde_json::Value::Array(arr) => {
            for val in arr {
                let got = find_audio_url(val);
                if !got.is_empty() { return got; }
            }
            String::new()
        }
        _ => String::new(),
    }
}

pub fn urlencode(s: &str) -> String {
    s.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect()
}

/// 从单引号伪 JSON 里按出现顺序抽字段值。
pub fn extract_fields(text: &str, marker: &str) -> Vec<String> {
    let mut out = vec![];
    let mut rest = text;
    while let Some(pos) = rest.find(marker) {
        let tail = &rest[pos + marker.len()..];
        match tail.find('\'') {
            Some(end) => { out.push(tail[..end].to_string()); rest = &tail[end..]; }
            None => break,
        }
    }
    out
}

fn norm(s: &str) -> String {
    s.replace("&nbsp;", " ").to_lowercase().chars()
        .filter(|c| c.is_alphanumeric()).collect()
}

/// 严格同曲：歌名互含（去括号后缀）、歌手对上、曲长差≤15秒（都已知时）。
pub fn same_song(
    title: &str, artist: &str, duration: Option<i64>,
    name: &str, singer: &str, dur: Option<i64>,
) -> bool {
    // 版本词不一致直接拒：原曲不要 Live/DJ/串烧/伴奏/翻唱版，反之亦然。
    // DJ 单独出现也算（旧版只认 dj版，漏了 (DJ)/DJ舞曲/串烧等形态）。
    let version = |s: &str| {
        let l = s.to_lowercase();
        ["live", "现场", "演唱会", "伴奏", "remix", "翻唱", "cover", "dj", "串烧",
         "夜店", "慢摇", "车载", "重低音", "电音", "混音", "加速版", "减速版",
         "变速", "降半音", "抖音", "舞曲", "酒吧", "蹦迪", "8d环绕"]
            .iter().filter(|w| l.contains(**w)).count()
    };
    if version(title) != version(name) { return false; }
    // 歌手栏挂 DJ 名的也是 DJ 版，原曲歌手不是 DJ 就拒。
    if version(artist) == 0 && version(singer) > 0 { return false; }
    let base = |s: &str| norm(s.split(['(', '（']).next().unwrap_or(s));
    let (t, n) = (base(title), base(name));
    if t.is_empty() || n.is_empty() || !(t.contains(&n) || n.contains(&t)) { return false; }
    let first_artist = artist.split(['/', '、', '&', ',']).next().unwrap_or(artist);
    let (a, s) = (norm(first_artist), norm(singer));
    if !a.is_empty() && !s.is_empty() && !s.contains(&a) && !a.contains(&s) { return false; }
    match (duration, dur) {
        (Some(d), Some(c)) if d > 0 && c > 0 => (d - c).abs() <= 15,
        _ => true,
    }
}

/// 失败分类：给面板日志一眼看清卡权益还是风控还是映射。
pub fn classify(detail: &[String]) -> &'static str {
    let j = detail.join(" ");
    if j.contains("fee=1") || j.contains("cannot=440003") || j.contains("item=404") { "paid_rights" }
    else if j.contains("purl=null") && j.contains("cookie=false") { "qq_anonymous" }
    else if j.contains("err=30020") || j.contains("err=1002") { "risk_control" }
    else if j.contains("cannot=440001") { "region" }
    else if j.contains("placeholder") { "placeholder_only" }
    else if j.contains("net_err") { "network" }
    else { "no_stream" }
}

/// 完整判定：非试听且大小对得上曲长（64kbps 下限），防试听片段冒充完整。
pub fn complete(chain: &Chain, duration: Option<i64>) -> bool {
    if chain.trial {
        return false;
    }
    match duration {
        Some(d) if d > 0 && chain.size > 0 => chain.size >= d * 8_000,
        _ => true,
    }
}

/// 请求日志刷终端：只记方法/路径/状态/耗时，查询串不记（里面可能带密钥）。
async fn request_log(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let started = Instant::now();
    let resp = next.run(req).await;
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) + 8 * 3600;
    eprintln!(
        "[{:02}:{:02}:{:02}] {} {} {} {}ms",
        secs / 3600 % 24,
        secs / 60 % 60,
        secs % 60,
        method,
        path,
        resp.status().as_u16(),
        started.elapsed().as_millis()
    );
    resp
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "ok": true,
        "service": "yieyu-music-rust-api",
        "protocol": "yieyu/v1",
        "platforms": ["netease", "kuwo", "kugou", "migu", "bilibili", "qq"],
    }))
}

fn stream_headers(url: &str) -> std::collections::HashMap<String, String> {
    let mut h = std::collections::HashMap::new();
    if url.contains("bilivideo") || url.contains("akamaized.net") {
        h.insert("Referer".to_string(), "https://www.bilibili.com/".to_string());
    }
    h
}

/// 金标网关平台码：IKUN 本体 wyy/qq/kugou/kuwo，LX 形态 wy/tx/kg/kw/mg。
/// 金标全套第一；金标无通道的咪咕/B站走自有原平台，跨源最后兜底不冒充原版。
fn golden_code(platform: &str) -> Option<&'static str> {
    match platform {
        "netease" => Some("wy"),
        "qq" => Some("tx"),
        "migu" => Some("mg"),
        "kuwo" => Some("kw"),
        "kugou" => Some("kg"),
        _ => None,
    }
}
fn golden_ikun_code(platform: &str) -> Option<&'static str> {
    match platform {
        "netease" => Some("wyy"),
        "qq" => Some("qq"),
        "kugou" => Some("kugou"),
        "kuwo" => Some("kuwo"),
        _ => None,
    }
}
fn golden_ladder(internal: &str) -> Vec<&'static str> {
    match internal {
        "master" => vec!["master", "flac24bit", "flac", "320k", "128k"],
        "flac" => vec!["flac", "320k", "128k"],
        "320k" => vec!["320k", "128k"],
        _ => vec!["128k"],
    }
}
fn golden_actual(word: &str, qual: &str) -> &'static str {
    match qual {
        "master" => "master",
        "flac24bit" | "hires" => "flac24bit",
        "flac" => "flac",
        "320k" => "320k",
        "128k" => "128k",
        _ => match word { "master" => "master", "flac24bit" => "flac24bit", "flac" => "flac", "320k" => "320k", _ => "128k" },
    }
}

/// 金标备用形态：主地址、http 形态、api 子域。源站间歇超时（实测成功率约25%），
/// 同一档串行重试6次轮换形态，命中率拉到八成以上；真实响应（非502+）不重试。
fn golden_bases(base: &str) -> Vec<String> {
    let base = base.trim_end_matches('/').to_string();
    let mut out = vec![base.clone()];
    if let Some(rest) = base.strip_prefix("https://") {
        out.push(format!("http://{rest}"));
        if let Some(host) = rest.strip_prefix("c.") {
            out.push(format!("https://api.{host}"));
        }
    }
    out
}
fn golden_attempt_base<'a>(bases: &'a [String], attempt: usize) -> &'a str {
    // 6次顺序：主、主、http、主、api子域、主 —— 主地址权重最高，备用形态穿插试
    let pick = [0usize, 0, 1, 0, 2, 0][attempt.min(5)];
    &bases[pick.min(bases.len() - 1)]
}

impl App {
    /// 只留金标全通道：每档先 IKUN 本体 POST /app/getUrl，再 LX GET /api/v0/url，
    /// 串行逐档降，完整明文首链即停；temp/占位/ekey 加密链拒绝。
    /// 源站 502/522/网络错是间歇超时不是真死：同一档串行重试6次轮换备用形态，
    /// 拿到真实响应（200/403等）才判定该档无链降下一档。单请求超时8秒封顶。
    async fn golden_resolve(&self, platform: &str, track_id: &str, internal: &str,
        title: Option<&str>, artist: Option<&str>, duration: Option<i64>)
        -> (Option<Chain>, Vec<String>) {
        let Some(base) = self.golden_base.as_deref() else {
            return (None, vec!["golden not_configured".into()]);
        };
        let lx = golden_code(platform);
        let ikun = golden_ikun_code(platform);
        if lx.is_none() && ikun.is_none() {
            return (None, vec!["golden not_applicable".into()]);
        }
        let raw_id = track_id.split('|').next().unwrap_or(track_id);
        let id = if platform == "kugou" { raw_id.to_lowercase() } else { raw_id.to_string() };
        // 已填 CDK 放第一位先试，不过再试空形态，不浪费 403 往返。
        let mut keys: Vec<Option<String>> = Vec::new();
        if let Some(k) = self.golden_key.lock().await.clone().filter(|k| !k.is_empty()) { keys.push(Some(k)); }
        keys.push(None);
        keys.push(Some(String::new()));
        let bases = golden_bases(base);
        let mut diag = Vec::new();
        let mut auth_dead = false;
        for word in golden_ladder(internal) {
            if auth_dead { break; }
            for attempt in 0..3usize {
                let base = golden_attempt_base(&bases, attempt);
                let mut origin_down = false;
                let mut answered = false;
                if let Some(code) = ikun {
                    for key in &keys {
                        let mut payload = serde_json::json!({"platform": code, "musicId": id, "quality": word});
                        if let Some(k) = key { payload["authst"] = serde_json::json!(k); }
                        let mut req = self.http.post(format!("{base}/app/getUrl"))
                            .timeout(Duration::from_secs(5))
                            .header("User-Agent", "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.6099.43 Mobile Safari/537.36")
                            .header("Accept", "application/json")
                            .header("Accept-Language", "zh-CN,zh;q=0.9");
                        if let Some(k) = key.as_deref().filter(|k| !k.is_empty()) { req = req.header("X-Request-Key", k); }
                        let resp = req.json(&payload).send().await;
                        let resp = match resp {
                            Ok(r) => r,
                            Err(e) => { diag.push(format!("golden ikun {word} try{} net_err {e}", attempt + 1)); origin_down = true; break; }
                        };
                        let status = resp.status().as_u16();
                        if status >= 502 { diag.push(format!("golden ikun {word} try{} http={status} origin_down", attempt + 1)); origin_down = true; break; }
                        if status != 403 { answered = true; }
                        let body: serde_json::Value = resp.json().await.unwrap_or_default();
                        let code2 = body.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
                        let link = body.get("url").and_then(|v| v.as_str()).unwrap_or("");
                        let qual = body.get("quality").and_then(|v| v.as_str()).unwrap_or("");
                        let ekey = body.get("ekey").and_then(|v| v.as_str()).unwrap_or("");
                        if status == 200 && (code2 == 0 || code2 == 200) && link.starts_with("http")
                            && qual != "temp" && !link.contains("error") && ekey.is_empty() {
                            let size = self.probe_size(link).await;
                            let chain = Chain { url: link.to_string(), qual: golden_actual(word, qual),
                                trial: false, expi: body.get("_cacheTTL").and_then(|v| v.as_i64()).unwrap_or(0), size };
                            if complete(&chain, duration) {
                                diag.push(format!("golden ikun ok {word} try{} qual={qual} bytes={size}", attempt + 1));
                                return (Some(chain), diag);
                            }
                            diag.push(format!("golden ikun {word} qual={qual} bytes={size} incomplete"));
                        } else {
                            diag.push(format!("golden ikun {word} http={status} code={code2} qual={qual} ekey={} no_complete", !ekey.is_empty()));
                            if status == 403 { auth_dead = true; }
                        }
                        if !(status == 403 || code2 == 403) { break; }
                    }
                }
                if let Some(code) = lx {
                    for key in &keys {
                        let mut req = self.http.get(format!("{base}/api/v0/url/{code}/{id}/{word}"))
                            .timeout(Duration::from_secs(5))
                            .header("User-Agent", UA);
                        if let Some(t) = title.filter(|t| !t.trim().is_empty()) { req = req.query(&[("title", t)]); }
                        if let Some(a) = artist.filter(|a| !a.trim().is_empty()) { req = req.query(&[("artist", a)]); }
                        if let Some(d) = duration.filter(|d| *d > 0) { req = req.query(&[("duration", d.to_string())]); }
                        if let Some(k) = key.as_deref().filter(|k| !k.is_empty()) { req = req.header("X-Request-Key", k).query(&[("key", k)]); }
                        let resp = match req.send().await {
                            Ok(r) => r,
                            Err(e) => { diag.push(format!("golden lx {word} try{} net_err {e}", attempt + 1)); origin_down = true; break; }
                        };
                        let status = resp.status().as_u16();
                        if status >= 502 { diag.push(format!("golden lx {word} try{} http={status} origin_down", attempt + 1)); origin_down = true; break; }
                        answered = true;
                        let body: serde_json::Value = resp.json().await.unwrap_or_default();
                        let code2 = body.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
                        let link = body.get("data").and_then(|v| v.as_str()).unwrap_or("");
                        let qual = body.pointer("/ext/qual").and_then(|v| v.as_str()).unwrap_or("");
                        if status == 200 && (code2 == 0 || code2 == 200) && link.starts_with("http")
                            && qual != "temp" && !link.contains("error") {
                            let size = self.probe_size(link).await;
                            let chain = Chain { url: link.to_string(), qual: golden_actual(word, qual),
                                trial: false, expi: body.pointer("/ext/expi").and_then(|v| v.as_i64()).unwrap_or(0), size };
                            if complete(&chain, duration) {
                                diag.push(format!("golden lx ok {word} try{} qual={qual} bytes={size}", attempt + 1));
                                return (Some(chain), diag);
                            }
                            diag.push(format!("golden lx {word} qual={qual} bytes={size} incomplete"));
                        } else {
                            diag.push(format!("golden lx {word} http={status} code={code2} qual={qual} no_complete"));
                        }
                        if !(status == 403 || code2 == 403) { break; }
                    }
                }
                if answered && !origin_down { break; }
                if attempt < 5 {
                    tokio::time::sleep(Duration::from_millis(400 * (attempt as u64 + 1))).await;
                }
            }
        }
        diag.push("golden_no_complete_all_forms".into());
        (None, diag)
    }
}

fn header_key(headers: &HeaderMap) -> Option<&str> {
    headers.get("x-yieyu-key").and_then(|v| v.to_str().ok())
}

async fn resolve_handler(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(req): Json<ResolveReq>,
) -> (StatusCode, Json<Envelope>) {
    let (status, env) = resolve_core(&app, &headers, header_key(&headers).map(str::to_string), req).await;
    (status, Json(env))
}

/// 解析核心：自有协议与 LX 兼容口共用同一条链（缓存→金标→原平台→跨源），不各写一份漂移。
async fn resolve_core(
    app: &Arc<App>,
    headers: &HeaderMap,
    key: Option<String>,
    req: ResolveReq,
) -> (StatusCode, Envelope) {
    let Some(auth) = app.resolve_auth(key.as_deref()).await else {
        return fail(StatusCode::UNAUTHORIZED, "YIEYU_UNAUTHORIZED", "密钥不对");
    };
    // 每钥匙限流：键是钥匙id，上限是这把钥匙自己的额度（修旧版丢弃 _limit 的 bug）。
    if !app.allow(&auth.kid, auth.limit).await {
        return fail(StatusCode::TOO_MANY_REQUESTS, "YIEYU_RATE_LIMITED", "请求太频");
    }
    if !app.count_resolve(&auth).await {
        return fail(StatusCode::TOO_MANY_REQUESTS, "YIEYU_DAILY_LIMITED", "今日次数到顶");
    }
    // 客人音质封顶 high，母带/无损只给主人。
    let mut req = req;
    req.quality = guest_capped_quality(&auth.role, &req.quality).to_string();
    if !matches!(req.platform.as_str(), "netease" | "kuwo" | "kugou" | "migu" | "qq" | "bilibili") {
        return fail(
            StatusCode::BAD_REQUEST,
            "YIEYU_PLATFORM_UNSUPPORTED",
            "该平台还没接通",
        );
    }
    let Some(internal) = own_quality(&req.quality) else {
        return fail(
            StatusCode::BAD_REQUEST,
            "YIEYU_QUALITY_INVALID",
            "音质词不对",
        );
    };
    let t0 = Instant::now();
    // 缓存第一：播过的歌真实字节在服务器上，没 VIP/直链过期也能播。
    let cache_id = SongCache::id(&req.platform, &req.track_id, internal);
    if let Some(meta) = app.cache.lookup(&cache_id) {
        *app.cache.hits.lock().await += 1;
        app.cache.touch(&cache_id, &meta);
        let host = headers.get(header::HOST).and_then(|v| v.to_str().ok())
            .unwrap_or("47.93.170.110:18083");
        // 签名短链2小时：地址里只有钥匙id+过期+签名，真钥匙不出查询串。
        let exp = now_secs() + 7200;
        let sig = cache_sig(&app.sign_secret, &cache_id, &auth.kid, exp);
        let detail = vec![format!("cache_hit=true bytes={} qual={}", meta.bytes, meta.quality)];
        app.record(&req.platform, &req.quality, true, t0.elapsed().as_millis() as u64,
            meta.bytes, req.title.as_deref().unwrap_or(""), &detail).await;
        return (StatusCode::OK, Envelope {
            ok: true,
            stream: Some(StreamOut {
                headers: Default::default(),
                url: format!("http://{host}/yieyu/v1/cache/{cache_id}?kid={}&exp={exp}&sig={sig}",
                    url_encode_component(&auth.kid)),
                quality: meta.quality.clone(),
                trial: false,
                expires_in_seconds: 0,
                bytes: meta.bytes,
            }),
            error: None,
            detail,
        });
    }
    // 金标第一（403多形态重试）；金标拿不到自有原平台第二，跨源最后兜底，默认能用不冒充原版。
    let (mut resolved, mut detail) = app.golden_resolve(&req.platform, &req.track_id, internal,
        req.title.as_deref(), req.artist.as_deref(), req.duration_seconds).await;
    if resolved.is_none() {
        let (got, diag) = app.resolve(&req.platform, &req.track_id, internal, req.duration_seconds).await;
        detail.extend(diag);
        resolved = got.filter(|c| !c.trial && complete(c, req.duration_seconds));
    }
    if resolved.is_none() {
        if let (Some(t), Some(a)) = (req.title.as_deref().filter(|t| !t.trim().is_empty()),
            req.artist.as_deref().filter(|a| !a.trim().is_empty())) {
            let (got, diag) = app.cross_resolve(&req.platform, &req.track_id, t, a, internal, req.duration_seconds).await;
            detail.extend(diag);
            resolved = got;
        }
    }
    if resolved.is_none() {
        detail.push(format!("class={}", classify(&detail)));
    }
    app.record(&req.platform, &req.quality, resolved.is_some(), t0.elapsed().as_millis() as u64,
        resolved.as_ref().map(|c| c.size).unwrap_or(0),
        req.title.as_deref().unwrap_or(""), &detail).await;
    // 完整链后台永久存真实字节，不挡首播、不封顶；下次重播走本地存储。
    // 客人钥匙不触发永久存：永久存+公网等于任何人能把硬盘塞满，只主人能存。
    if let Some(chain) = resolved.clone().filter(|c| !auth.is_guest() && !c.trial && c.size > 0
        && complete(c, req.duration_seconds)) {
        let app2 = app.clone();
        let (platform, track_id, title) = (req.platform.clone(), req.track_id.clone(),
            req.title.clone().unwrap_or_default());
        tokio::spawn(async move {
            app2.cache_store(cache_id, platform, track_id, title, chain).await;
        });
    }
    match resolved {
        Some(chain) => (
            StatusCode::OK,
            Envelope {
                ok: true,
                stream: Some(StreamOut {
                    headers: stream_headers(&chain.url),
                    url: chain.url,
                    quality: own_quality_name(chain.qual).to_string(),
                    trial: chain.trial,
                    expires_in_seconds: chain.expi,
                    bytes: chain.size,
                }),
                error: None,
                detail,
            },
        ),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Envelope {
                ok: false,
                stream: None,
                error: Some(ErrorOut {
                    code: "YIEYU_NO_STREAM",
                    message: "没拿到能播的链（账号权益/地区）".into(),
                }),
                detail,
            },
        ),
    }
}

/// LX 二字码 → 自有平台名。软件自定义网关只发 wy/kg/kw，tx/mg/bi 是落雪脚本同形一并认。
fn lx_platform(code: &str) -> Option<&'static str> {
    match code {
        "wy" => Some("netease"),
        "kg" => Some("kugou"),
        "kw" => Some("kuwo"),
        "tx" => Some("qq"),
        "mg" => Some("migu"),
        "bi" => Some("bilibili"),
        _ => None,
    }
}

/// LX 音质词 → 自有音质词。flac24bit 与 flac 同走 lossless 梯子（内部从 flac 起试）。
fn lx_quality(word: &str) -> Option<&'static str> {
    match word {
        "master" => Some("studio"),
        "flac24bit" | "flac" => Some("lossless"),
        "320k" => Some("high"),
        "128k" => Some("standard"),
        _ => None,
    }
}

/// 自有报档词 → LX ext.qual 词，不冒充：lossless 只报 flac 不报 flac24bit。
fn lx_qual_name(own: &str) -> &'static str {
    match own {
        "studio" => "master",
        "lossless" => "flac",
        "high" => "320k",
        _ => "128k",
    }
}

/// LX 兼容口：软件自定义网关填本服务地址（如 Termux http://127.0.0.1:1102）时走这条。
/// GET /api/v0/url/{wy|kg|kw|tx|mg|bi}/{id}/{master|flac24bit|flac|320k|128k}
///   ?title=&artist=&duration=&key=，密钥也可走 X-Request-Key 头（软件默认形态）。
/// 没设 PUBLIC_TOKEN 时不验密钥（Termux 本机默认就能用，软件卡密框随便填什么都过）；
/// 设了就按 resolve_auth 验主密钥/APP_TOKEN/分发密钥。响应 LX 形态 {code,msg,data,ext:{qual,expi}}。
async fn lx_url_handler(
    State(app): State<Arc<App>>,
    Path((source, id, quality)): Path<(String, String, String)>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> (StatusCode, Json<serde_json::Value>) {
    let lx_fail = |status: StatusCode, code: i64, msg: &str| {
        (status, Json(serde_json::json!({ "code": code, "msg": msg, "data": null })))
    };
    let Some(platform) = lx_platform(&source) else {
        return lx_fail(StatusCode::OK, 400, "平台不支持");
    };
    let Some(own_q) = lx_quality(&quality) else {
        return lx_fail(StatusCode::OK, 400, "音质词不对");
    };
    let key = headers.get("x-request-key").and_then(|v| v.to_str().ok()).map(str::to_string)
        .or_else(|| header_key(&headers).map(str::to_string))
        .or_else(|| q.get("key").cloned());
    let req = ResolveReq {
        platform: platform.to_string(),
        track_id: id,
        quality: own_q.to_string(),
        duration_seconds: q.get("duration").and_then(|v| v.parse::<i64>().ok()).filter(|v| *v > 0),
        title: q.get("title").cloned(),
        artist: q.get("artist").cloned(),
    };
    let (status, env) = resolve_core(&app, &headers, key, req).await;
    match env.stream {
        Some(stream) => (StatusCode::OK, Json(serde_json::json!({
            "code": 0,
            "msg": "ok",
            "data": stream.url,
            "ext": {
                "qual": if stream.trial { "temp" } else { lx_qual_name(&stream.quality) },
                "expi": stream.expires_in_seconds,
            },
        }))),
        // 鉴权/限流原样透 HTTP 码让软件梯子立即停；没链回 200+code=503 让梯子降档继续试。
        None => {
            let msg = env.error.map(|e| e.message).unwrap_or_else(|| "没拿到能播的链".into());
            let code = status.as_u16() as i64;
            let http = if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::TOO_MANY_REQUESTS) {
                status
            } else {
                StatusCode::OK
            };
            lx_fail(http, code, &msg)
        }
    }
}

impl App {
    /// 后台下载完整链全字节落盘：字节数与解析报数一致才原子改名，防半截/试听冒充。
    async fn cache_store(&self, id: String, platform: String, track_id: String,
        title: String, chain: Chain) {
        if self.cache.lookup(&id).is_some() { return; }
        {
            let mut ing = self.cache.downloading.lock().await;
            if !ing.insert(id.clone()) { return; }
        }
        let _done = self.cache_download(&id, &platform, &track_id, &title, &chain).await;
        self.cache.downloading.lock().await.remove(&id);
        // 永久存：落盘后不淘汰任何已存歌曲。
    }
    async fn cache_download(&self, id: &str, platform: &str, track_id: &str,
        title: &str, chain: &Chain) -> bool {
        let mut req = self.http.get(&chain.url).header("User-Agent", UA)
            .timeout(Duration::from_secs(180));
        for (k, v) in stream_headers(&chain.url) { req = req.header(k, v); }
        let Ok(mut resp) = req.send().await else { return false };
        if !resp.status().is_success() { return false; }
        let content_type = resp.headers().get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()).unwrap_or("audio/mpeg").to_string();
        let tmp = format!("{}/{id}.tmp", self.cache.dir);
        let mut file = match std::fs::File::create(&tmp) { Ok(f) => f, Err(_) => return false };
        let mut written: i64 = 0;
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    use std::io::Write;
                    if file.write_all(&chunk).is_err() { let _ = std::fs::remove_file(&tmp); return false; }
                    written += chunk.len() as i64;
                    if written > chain.size { let _ = std::fs::remove_file(&tmp); return false; }
                }
                Ok(None) => break,
                Err(_) => { let _ = std::fs::remove_file(&tmp); return false; }
            }
        }
        drop(file);
        if written != chain.size { let _ = std::fs::remove_file(&tmp); return false; }
        if std::fs::rename(&tmp, self.cache.bin_path(id)).is_err() { return false; }
        let meta = CacheMeta {
            platform: platform.into(), track_id: track_id.into(),
            quality: own_quality_name(chain.qual).into(), bytes: written,
            content_type, title: title.into(), last_access: now_secs(),
        };
        match serde_json::to_string(&meta) {
            Ok(t) => save_cookie_file(&self.cache.meta_path(id), &t),
            Err(_) => false,
        }
    }
}

/// 拉流并发守卫：流结束/断开时自动释放全局名额和每钥匙计数。
struct StreamGuard {
    _permit: tokio::sync::OwnedSemaphorePermit,
    counts: Arc<Mutex<HashMap<String, u32>>>,
    kid: String,
}
impl Drop for StreamGuard {
    fn drop(&mut self) {
        if let Ok(mut c) = self.counts.try_lock() {
            if let Some(n) = c.get_mut(&self.kid) { *n = n.saturating_sub(1); }
        }
    }
}

/// 缓存文件流式发送：64KB一块读一块发，整首歌不再读进内存。
struct FileChunkStream {
    file: tokio::fs::File,
    remaining: u64,
    _guard: StreamGuard,
}
impl futures_core::Stream for FileChunkStream {
    type Item = Result<axum::body::Bytes, std::io::Error>;
    fn poll_next(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>)
        -> std::task::Poll<Option<Self::Item>> {
        use tokio::io::AsyncRead;
        if self.remaining == 0 { return std::task::Poll::Ready(None); }
        let want = self.remaining.min(65536) as usize;
        let mut buf = vec![0u8; want];
        let mut read_buf = tokio::io::ReadBuf::new(&mut buf);
        match std::pin::Pin::new(&mut self.file).poll_read(cx, &mut read_buf) {
            std::task::Poll::Ready(Ok(())) => {
                let n = read_buf.filled().len();
                if n == 0 { self.remaining = 0; return std::task::Poll::Ready(None); }
                self.remaining -= n as u64;
                buf.truncate(n);
                std::task::Poll::Ready(Some(Ok(axum::body::Bytes::from(buf))))
            }
            std::task::Poll::Ready(Err(e)) => std::task::Poll::Ready(Some(Err(e))),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

/// 缓存字节回放：签名短链（kid+exp+sig，2小时）优先，旧 ?key=/header 形态兼容；
/// Range 拖进度，流式发送，全局并发32、每把客人钥匙并发2、客人每日2GB。
async fn cache_handler(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if id.len() != 64 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
        return (StatusCode::BAD_REQUEST, "缓存id不对").into_response();
    }
    // 身份：带 sig 走签名验（篡改/过期403，吊销后 kid_alive 挡）；不带走旧钥匙形态。
    let (kid, role) = if let Some(sig) = q.get("sig") {
        let kid = q.get("kid").cloned().unwrap_or_default();
        let exp: i64 = q.get("exp").and_then(|v| v.parse().ok()).unwrap_or(0);
        if !cache_sig_ok(&app.sign_secret, &id, &kid, exp, sig, now_secs()) {
            return (StatusCode::FORBIDDEN, "签名不对或过期").into_response();
        }
        match app.kid_alive(&kid).await {
            Some(role) => (kid, role),
            None => return (StatusCode::FORBIDDEN, "钥匙已吊销或过期").into_response(),
        }
    } else {
        let key = header_key(&headers).map(str::to_string).or_else(|| q.get("key").cloned());
        match app.resolve_auth(key.as_deref()).await {
            Some(a) => (a.kid, a.role),
            None => return (StatusCode::UNAUTHORIZED, "密钥不对").into_response(),
        }
    };
    let Some(meta) = app.cache.lookup(&id) else {
        return (StatusCode::NOT_FOUND, "缓存里没有").into_response();
    };
    let total = meta.bytes as u64;
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok())
        .and_then(|h| parse_range(h, total));
    let (start, end, status) = match range {
        Some((s, e)) => (s, e, StatusCode::PARTIAL_CONTENT),
        None => (0, total - 1, StatusCode::OK),
    };
    let len = end - start + 1;
    if !app.charge_bytes(&kid, &role, len).await {
        return (StatusCode::TOO_MANY_REQUESTS, "今日流量到顶").into_response();
    }
    // 并发帽：全局32先占，每把客人钥匙最多2条同时拉。
    let Ok(permit) = app.stream_sem.clone().try_acquire_owned() else {
        return (StatusCode::TOO_MANY_REQUESTS, "拉流并发到顶").into_response();
    };
    if role == "guest" {
        let mut counts = app.stream_counts.lock().await;
        let n = counts.entry(kid.clone()).or_insert(0);
        if *n >= 2 {
            return (StatusCode::TOO_MANY_REQUESTS, "这把钥匙拉流并发到顶").into_response();
        }
        *n += 1;
    }
    let guard = StreamGuard { _permit: permit, counts: app.stream_counts.clone(), kid: kid.clone() };
    let mut file = match tokio::fs::File::open(app.cache.bin_path(&id)).await {
        Ok(f) => f,
        Err(_) => return (StatusCode::NOT_FOUND, "缓存文件没了").into_response(),
    };
    use tokio::io::AsyncSeekExt;
    if file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "缓存读失败").into_response();
    }
    app.cache.touch(&id, &meta);
    let stream = FileChunkStream { file, remaining: len, _guard: guard };
    let mut resp = Response::new(axum::body::Body::from_stream(stream));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, meta.content_type.parse().unwrap_or(
        header::HeaderValue::from_static("audio/mpeg")));
    h.insert(header::ACCEPT_RANGES, header::HeaderValue::from_static("bytes"));
    h.insert(header::CONTENT_LENGTH, len.into());
    if status == StatusCode::PARTIAL_CONTENT {
        if let Ok(v) = format!("bytes {start}-{end}/{total}").parse() {
            h.insert(header::CONTENT_RANGE, v);
        }
    }
    resp
}

/// 扫码上游一发：weapi 加密 POST 形态优先（803 的 cookie 在响应体），
/// 裸 GET /api 形态兜底。回 (Set-Cookie 头清单, 响应体)。
async fn qr_upstream(app: &App, weapi_path: &str, payload: serde_json::Value, get_url: &str)
    -> Option<(Vec<String>, serde_json::Value)> {
    let form = [("params", weapi_params(&payload)),
                ("encSecKey", WEAPI_ENC_SEC_KEY.to_string())];
    let weapi = app.http
        .post(format!("https://music.163.com/weapi/{weapi_path}?csrf_token="))
        .header("User-Agent", UA)
        .header("Referer", "https://music.163.com/")
        .header("Cookie", FINGERPRINT)
        .form(&form)
        .send().await;
    if let Ok(resp) = weapi {
        let set_cookies: Vec<String> = resp.headers()
            .get_all(reqwest::header::SET_COOKIE).iter()
            .filter_map(|v| v.to_str().ok().map(str::to_string)).collect();
        if let Ok(body) = resp.json::<serde_json::Value>().await {
            let code = body.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
            if matches!(code, 200 | 800..=803) { return Some((set_cookies, body)); }
        }
    }
    let resp = app.http.get(get_url)
        .header("User-Agent", UA)
        .header("Referer", "https://music.163.com/")
        .send().await.ok()?;
    let set_cookies: Vec<String> = resp.headers()
        .get_all(reqwest::header::SET_COOKIE).iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string)).collect();
    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    Some((set_cookies, body))
}

/// 扫码开始：拿 unikey，状态机进 WaitingScan，前端拿 key 拼二维码。
async fn qr_start(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> (StatusCode, Json<serde_json::Value>) {
    if !app.token_ok(header_key(&headers)) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"code":401,"msg":"token 不对"})),
        );
    }
    let body = qr_upstream(&app, "login/qrcode/unikey",
        serde_json::json!({"type": 1, "csrf_token": ""}),
        "https://music.163.com/api/login/qrcode/unikey?type=1").await
        .map(|(_, b)| b);
    let unikey = body
        .as_ref()
        .and_then(|b| b.get("unikey"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    match unikey {
        Some(key) => {
            let mut auth = app.auth.lock().await;
            auth.state = AuthState::WaitingScan;
            auth.unikey = Some(key.clone());
            (
                StatusCode::OK,
                Json(serde_json::json!({"code":200,"unikey":key,"state":"waiting_scan"})),
            )
        }
        None => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"code":502,"msg":"拿不到 unikey"})),
        ),
    }
}

/// 扫码轮询：801 待扫 / 802 待确认 / 803 成功存 cookie / 800 过期。
async fn qr_check(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> (StatusCode, Json<serde_json::Value>) {
    if !app.token_ok(header_key(&headers)) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"code":401,"msg":"token 不对"})),
        );
    }
    let key = {
        let auth = app.auth.lock().await;
        match &auth.unikey {
            Some(k) => k.clone(),
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"code":400,"msg":"先 qr/start"})),
                )
            }
        }
    };
    let get_url = format!("https://music.163.com/api/login/qrcode/client/login?type=1&key={key}");
    let Some((mut set_cookies, body)) = qr_upstream(&app, "login/qrcode/client/login",
        serde_json::json!({"key": key, "type": 1, "csrf_token": ""}), &get_url).await else {
        return (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"code":502,"msg":"轮询失败"})),
        );
    };
    let mut code = body.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
    let mut merged = merge_cookie_pairs(&set_cookies, body.get("cookie").and_then(|v| v.as_str()));
    // weapi 803 但没 MUSIC_U：再用裸 GET 形态补一发，两份 cookie 合并。
    if code == 803 && !has_music_u(Some(&merged)) {
        if let Ok(resp) = app.http.get(&get_url)
            .header("User-Agent", UA)
            .header("Referer", "https://music.163.com/")
            .send().await {
            set_cookies.extend(resp.headers().get_all(reqwest::header::SET_COOKIE).iter()
                .filter_map(|v| v.to_str().ok().map(str::to_string)));
            let body2: serde_json::Value = resp.json().await.unwrap_or_default();
            if body2.get("code").and_then(|v| v.as_i64()) == Some(803) {
                merged = merge_cookie_pairs(&set_cookies,
                    body2.get("cookie").and_then(|v| v.as_str())
                        .or_else(|| body.get("cookie").and_then(|v| v.as_str())));
            }
        }
    }
    let _ = &mut code;
    let merged_ok = code == 803 && has_music_u(Some(&merged));
    let mut saved = false;
    if merged_ok {
        saved = save_cookie_file(&cookie_file(), &merged);
        if let Some(path) = platform_cookie_file("netease") {
            saved = save_cookie_file(&path, &merged) && saved;
        }
        app.cookies.lock().await.insert("netease".to_string(), merged.clone());
    }
    let mut auth = app.auth.lock().await;
    // 轮询竞态：已存完整登录态后，后到的残缺 803/过期响应不许降级。
    if !merged_ok && has_music_u(auth.cookie.as_deref()) && matches!(code, 800 | 803) {
        let has_u = true;
        return (StatusCode::OK, Json(serde_json::json!({"code":803,"state":AuthState::Authorized,
            "has_cookie":true,"has_music_u":has_u,"saved":true,
            "cookie_source":auth.cookie_source,
            "cookie_keys":cookie_keys(auth.cookie.as_deref())})));
    }
    auth.state = match code {
        801 => AuthState::WaitingScan,
        802 => AuthState::WaitingConfirm,
        // 803 但没 MUSIC_U 是残缺登录态：不覆盖旧 cookie、不标授权成功，如实 Failed。
        803 if merged_ok => {
            auth.cookie = Some(merged);
            auth.cookie_source = "qr";
            auth.last_refresh = Some(Instant::now());
            AuthState::Authorized
        }
        800 => AuthState::Expired,
        _ => AuthState::Failed,
    };
    let has_u = has_music_u(auth.cookie.as_deref());
    (
        StatusCode::OK,
        Json(serde_json::json!({"code":code,"state":auth.state,
            "has_cookie":auth.cookie.is_some(),"has_music_u":has_u,
            "saved":saved,"cookie_source":auth.cookie_source,
            "cookie_keys":cookie_keys(auth.cookie.as_deref())})),
    )
}


/// 扫码页（手机浏览器开）：页面自己调 qr/start 渲染二维码、轮询 qr/check。
/// key 从地址栏 ?key= 读，只在浏览器本地用；二维码内容是网易云官方登录链接。
async fn qr_page() -> impl axum::response::IntoResponse {
    // 禁缓存：旧版页面 JS 曾只看 803 就报授权成功，残缺登录态也报喜。
    ([(axum::http::header::CACHE_CONTROL, "no-store")],
     axum::response::Html(QR_PAGE))
}

const QR_PAGE: &str = r##"<!doctype html><html lang="zh"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>夜雨解析 网易云扫码</title>
<script>/* qrcodejs 1.0.0 MIT 内嵌 不走境外CDN */
var QRCode;!function(){function a(a){this.mode=c.MODE_8BIT_BYTE,this.data=a,this.parsedData=[];for(var b=[],d=0,e=this.data.length;e>d;d++){var f=this.data.charCodeAt(d);f>65536?(b[0]=240|(1835008&f)>>>18,b[1]=128|(258048&f)>>>12,b[2]=128|(4032&f)>>>6,b[3]=128|63&f):f>2048?(b[0]=224|(61440&f)>>>12,b[1]=128|(4032&f)>>>6,b[2]=128|63&f):f>128?(b[0]=192|(1984&f)>>>6,b[1]=128|63&f):b[0]=f,this.parsedData=this.parsedData.concat(b)}this.parsedData.length!=this.data.length&&(this.parsedData.unshift(191),this.parsedData.unshift(187),this.parsedData.unshift(239))}function b(a,b){this.typeNumber=a,this.errorCorrectLevel=b,this.modules=null,this.moduleCount=0,this.dataCache=null,this.dataList=[]}function i(a,b){if(void 0==a.length)throw new Error(a.length+"/"+b);for(var c=0;c<a.length&&0==a[c];)c++;this.num=new Array(a.length-c+b);for(var d=0;d<a.length-c;d++)this.num[d]=a[d+c]}function j(a,b){this.totalCount=a,this.dataCount=b}function k(){this.buffer=[],this.length=0}function m(){return"undefined"!=typeof CanvasRenderingContext2D}function n(){var a=!1,b=navigator.userAgent;return/android/i.test(b)&&(a=!0,aMat=b.toString().match(/android ([0-9]\.[0-9])/i),aMat&&aMat[1]&&(a=parseFloat(aMat[1]))),a}function r(a,b){for(var c=1,e=s(a),f=0,g=l.length;g>=f;f++){var h=0;switch(b){case d.L:h=l[f][0];break;case d.M:h=l[f][1];break;case d.Q:h=l[f][2];break;case d.H:h=l[f][3]}if(h>=e)break;c++}if(c>l.length)throw new Error("Too long data");return c}function s(a){var b=encodeURI(a).toString().replace(/\%[0-9a-fA-F]{2}/g,"a");return b.length+(b.length!=a?3:0)}a.prototype={getLength:function(){return this.parsedData.length},write:function(a){for(var b=0,c=this.parsedData.length;c>b;b++)a.put(this.parsedData[b],8)}},b.prototype={addData:function(b){var c=new a(b);this.dataList.push(c),this.dataCache=null},isDark:function(a,b){if(0>a||this.moduleCount<=a||0>b||this.moduleCount<=b)throw new Error(a+","+b);return this.modules[a][b]},getModuleCount:function(){return this.moduleCount},make:function(){this.makeImpl(!1,this.getBestMaskPattern())},makeImpl:function(a,c){this.moduleCount=4*this.typeNumber+17,this.modules=new Array(this.moduleCount);for(var d=0;d<this.moduleCount;d++){this.modules[d]=new Array(this.moduleCount);for(var e=0;e<this.moduleCount;e++)this.modules[d][e]=null}this.setupPositionProbePattern(0,0),this.setupPositionProbePattern(this.moduleCount-7,0),this.setupPositionProbePattern(0,this.moduleCount-7),this.setupPositionAdjustPattern(),this.setupTimingPattern(),this.setupTypeInfo(a,c),this.typeNumber>=7&&this.setupTypeNumber(a),null==this.dataCache&&(this.dataCache=b.createData(this.typeNumber,this.errorCorrectLevel,this.dataList)),this.mapData(this.dataCache,c)},setupPositionProbePattern:function(a,b){for(var c=-1;7>=c;c++)if(!(-1>=a+c||this.moduleCount<=a+c))for(var d=-1;7>=d;d++)-1>=b+d||this.moduleCount<=b+d||(this.modules[a+c][b+d]=c>=0&&6>=c&&(0==d||6==d)||d>=0&&6>=d&&(0==c||6==c)||c>=2&&4>=c&&d>=2&&4>=d?!0:!1)},getBestMaskPattern:function(){for(var a=0,b=0,c=0;8>c;c++){this.makeImpl(!0,c);var d=f.getLostPoint(this);(0==c||a>d)&&(a=d,b=c)}return b},createMovieClip:function(a,b,c){var d=a.createEmptyMovieClip(b,c),e=1;this.make();for(var f=0;f<this.modules.length;f++)for(var g=f*e,h=0;h<this.modules[f].length;h++){var i=h*e,j=this.modules[f][h];j&&(d.beginFill(0,100),d.moveTo(i,g),d.lineTo(i+e,g),d.lineTo(i+e,g+e),d.lineTo(i,g+e),d.endFill())}return d},setupTimingPattern:function(){for(var a=8;a<this.moduleCount-8;a++)null==this.modules[a][6]&&(this.modules[a][6]=0==a%2);for(var b=8;b<this.moduleCount-8;b++)null==this.modules[6][b]&&(this.modules[6][b]=0==b%2)},setupPositionAdjustPattern:function(){for(var a=f.getPatternPosition(this.typeNumber),b=0;b<a.length;b++)for(var c=0;c<a.length;c++){var d=a[b],e=a[c];if(null==this.modules[d][e])for(var g=-2;2>=g;g++)for(var h=-2;2>=h;h++)this.modules[d+g][e+h]=-2==g||2==g||-2==h||2==h||0==g&&0==h?!0:!1}},setupTypeNumber:function(a){for(var b=f.getBCHTypeNumber(this.typeNumber),c=0;18>c;c++){var d=!a&&1==(1&b>>c);this.modules[Math.floor(c/3)][c%3+this.moduleCount-8-3]=d}for(var c=0;18>c;c++){var d=!a&&1==(1&b>>c);this.modules[c%3+this.moduleCount-8-3][Math.floor(c/3)]=d}},setupTypeInfo:function(a,b){for(var c=this.errorCorrectLevel<<3|b,d=f.getBCHTypeInfo(c),e=0;15>e;e++){var g=!a&&1==(1&d>>e);6>e?this.modules[e][8]=g:8>e?this.modules[e+1][8]=g:this.modules[this.moduleCount-15+e][8]=g}for(var e=0;15>e;e++){var g=!a&&1==(1&d>>e);8>e?this.modules[8][this.moduleCount-e-1]=g:9>e?this.modules[8][15-e-1+1]=g:this.modules[8][15-e-1]=g}this.modules[this.moduleCount-8][8]=!a},mapData:function(a,b){for(var c=-1,d=this.moduleCount-1,e=7,g=0,h=this.moduleCount-1;h>0;h-=2)for(6==h&&h--;;){for(var i=0;2>i;i++)if(null==this.modules[d][h-i]){var j=!1;g<a.length&&(j=1==(1&a[g]>>>e));var k=f.getMask(b,d,h-i);k&&(j=!j),this.modules[d][h-i]=j,e--,-1==e&&(g++,e=7)}if(d+=c,0>d||this.moduleCount<=d){d-=c,c=-c;break}}}},b.PAD0=236,b.PAD1=17,b.createData=function(a,c,d){for(var e=j.getRSBlocks(a,c),g=new k,h=0;h<d.length;h++){var i=d[h];g.put(i.mode,4),g.put(i.getLength(),f.getLengthInBits(i.mode,a)),i.write(g)}for(var l=0,h=0;h<e.length;h++)l+=e[h].dataCount;if(g.getLengthInBits()>8*l)throw new Error("code length overflow. ("+g.getLengthInBits()+">"+8*l+")");for(g.getLengthInBits()+4<=8*l&&g.put(0,4);0!=g.getLengthInBits()%8;)g.putBit(!1);for(;;){if(g.getLengthInBits()>=8*l)break;if(g.put(b.PAD0,8),g.getLengthInBits()>=8*l)break;g.put(b.PAD1,8)}return b.createBytes(g,e)},b.createBytes=function(a,b){for(var c=0,d=0,e=0,g=new Array(b.length),h=new Array(b.length),j=0;j<b.length;j++){var k=b[j].dataCount,l=b[j].totalCount-k;d=Math.max(d,k),e=Math.max(e,l),g[j]=new Array(k);for(var m=0;m<g[j].length;m++)g[j][m]=255&a.buffer[m+c];c+=k;var n=f.getErrorCorrectPolynomial(l),o=new i(g[j],n.getLength()-1),p=o.mod(n);h[j]=new Array(n.getLength()-1);for(var m=0;m<h[j].length;m++){var q=m+p.getLength()-h[j].length;h[j][m]=q>=0?p.get(q):0}}for(var r=0,m=0;m<b.length;m++)r+=b[m].totalCount;for(var s=new Array(r),t=0,m=0;d>m;m++)for(var j=0;j<b.length;j++)m<g[j].length&&(s[t++]=g[j][m]);for(var m=0;e>m;m++)for(var j=0;j<b.length;j++)m<h[j].length&&(s[t++]=h[j][m]);return s};for(var c={MODE_NUMBER:1,MODE_ALPHA_NUM:2,MODE_8BIT_BYTE:4,MODE_KANJI:8},d={L:1,M:0,Q:3,H:2},e={PATTERN000:0,PATTERN001:1,PATTERN010:2,PATTERN011:3,PATTERN100:4,PATTERN101:5,PATTERN110:6,PATTERN111:7},f={PATTERN_POSITION_TABLE:[[],[6,18],[6,22],[6,26],[6,30],[6,34],[6,22,38],[6,24,42],[6,26,46],[6,28,50],[6,30,54],[6,32,58],[6,34,62],[6,26,46,66],[6,26,48,70],[6,26,50,74],[6,30,54,78],[6,30,56,82],[6,30,58,86],[6,34,62,90],[6,28,50,72,94],[6,26,50,74,98],[6,30,54,78,102],[6,28,54,80,106],[6,32,58,84,110],[6,30,58,86,114],[6,34,62,90,118],[6,26,50,74,98,122],[6,30,54,78,102,126],[6,26,52,78,104,130],[6,30,56,82,108,134],[6,34,60,86,112,138],[6,30,58,86,114,142],[6,34,62,90,118,146],[6,30,54,78,102,126,150],[6,24,50,76,102,128,154],[6,28,54,80,106,132,158],[6,32,58,84,110,136,162],[6,26,54,82,110,138,166],[6,30,58,86,114,142,170]],G15:1335,G18:7973,G15_MASK:21522,getBCHTypeInfo:function(a){for(var b=a<<10;f.getBCHDigit(b)-f.getBCHDigit(f.G15)>=0;)b^=f.G15<<f.getBCHDigit(b)-f.getBCHDigit(f.G15);return(a<<10|b)^f.G15_MASK},getBCHTypeNumber:function(a){for(var b=a<<12;f.getBCHDigit(b)-f.getBCHDigit(f.G18)>=0;)b^=f.G18<<f.getBCHDigit(b)-f.getBCHDigit(f.G18);return a<<12|b},getBCHDigit:function(a){for(var b=0;0!=a;)b++,a>>>=1;return b},getPatternPosition:function(a){return f.PATTERN_POSITION_TABLE[a-1]},getMask:function(a,b,c){switch(a){case e.PATTERN000:return 0==(b+c)%2;case e.PATTERN001:return 0==b%2;case e.PATTERN010:return 0==c%3;case e.PATTERN011:return 0==(b+c)%3;case e.PATTERN100:return 0==(Math.floor(b/2)+Math.floor(c/3))%2;case e.PATTERN101:return 0==b*c%2+b*c%3;case e.PATTERN110:return 0==(b*c%2+b*c%3)%2;case e.PATTERN111:return 0==(b*c%3+(b+c)%2)%2;default:throw new Error("bad maskPattern:"+a)}},getErrorCorrectPolynomial:function(a){for(var b=new i([1],0),c=0;a>c;c++)b=b.multiply(new i([1,g.gexp(c)],0));return b},getLengthInBits:function(a,b){if(b>=1&&10>b)switch(a){case c.MODE_NUMBER:return 10;case c.MODE_ALPHA_NUM:return 9;case c.MODE_8BIT_BYTE:return 8;case c.MODE_KANJI:return 8;default:throw new Error("mode:"+a)}else if(27>b)switch(a){case c.MODE_NUMBER:return 12;case c.MODE_ALPHA_NUM:return 11;case c.MODE_8BIT_BYTE:return 16;case c.MODE_KANJI:return 10;default:throw new Error("mode:"+a)}else{if(!(41>b))throw new Error("type:"+b);switch(a){case c.MODE_NUMBER:return 14;case c.MODE_ALPHA_NUM:return 13;case c.MODE_8BIT_BYTE:return 16;case c.MODE_KANJI:return 12;default:throw new Error("mode:"+a)}}},getLostPoint:function(a){for(var b=a.getModuleCount(),c=0,d=0;b>d;d++)for(var e=0;b>e;e++){for(var f=0,g=a.isDark(d,e),h=-1;1>=h;h++)if(!(0>d+h||d+h>=b))for(var i=-1;1>=i;i++)0>e+i||e+i>=b||(0!=h||0!=i)&&g==a.isDark(d+h,e+i)&&f++;f>5&&(c+=3+f-5)}for(var d=0;b-1>d;d++)for(var e=0;b-1>e;e++){var j=0;a.isDark(d,e)&&j++,a.isDark(d+1,e)&&j++,a.isDark(d,e+1)&&j++,a.isDark(d+1,e+1)&&j++,(0==j||4==j)&&(c+=3)}for(var d=0;b>d;d++)for(var e=0;b-6>e;e++)a.isDark(d,e)&&!a.isDark(d,e+1)&&a.isDark(d,e+2)&&a.isDark(d,e+3)&&a.isDark(d,e+4)&&!a.isDark(d,e+5)&&a.isDark(d,e+6)&&(c+=40);for(var e=0;b>e;e++)for(var d=0;b-6>d;d++)a.isDark(d,e)&&!a.isDark(d+1,e)&&a.isDark(d+2,e)&&a.isDark(d+3,e)&&a.isDark(d+4,e)&&!a.isDark(d+5,e)&&a.isDark(d+6,e)&&(c+=40);for(var k=0,e=0;b>e;e++)for(var d=0;b>d;d++)a.isDark(d,e)&&k++;var l=Math.abs(100*k/b/b-50)/5;return c+=10*l}},g={glog:function(a){if(1>a)throw new Error("glog("+a+")");return g.LOG_TABLE[a]},gexp:function(a){for(;0>a;)a+=255;for(;a>=256;)a-=255;return g.EXP_TABLE[a]},EXP_TABLE:new Array(256),LOG_TABLE:new Array(256)},h=0;8>h;h++)g.EXP_TABLE[h]=1<<h;for(var h=8;256>h;h++)g.EXP_TABLE[h]=g.EXP_TABLE[h-4]^g.EXP_TABLE[h-5]^g.EXP_TABLE[h-6]^g.EXP_TABLE[h-8];for(var h=0;255>h;h++)g.LOG_TABLE[g.EXP_TABLE[h]]=h;i.prototype={get:function(a){return this.num[a]},getLength:function(){return this.num.length},multiply:function(a){for(var b=new Array(this.getLength()+a.getLength()-1),c=0;c<this.getLength();c++)for(var d=0;d<a.getLength();d++)b[c+d]^=g.gexp(g.glog(this.get(c))+g.glog(a.get(d)));return new i(b,0)},mod:function(a){if(this.getLength()-a.getLength()<0)return this;for(var b=g.glog(this.get(0))-g.glog(a.get(0)),c=new Array(this.getLength()),d=0;d<this.getLength();d++)c[d]=this.get(d);for(var d=0;d<a.getLength();d++)c[d]^=g.gexp(g.glog(a.get(d))+b);return new i(c,0).mod(a)}},j.RS_BLOCK_TABLE=[[1,26,19],[1,26,16],[1,26,13],[1,26,9],[1,44,34],[1,44,28],[1,44,22],[1,44,16],[1,70,55],[1,70,44],[2,35,17],[2,35,13],[1,100,80],[2,50,32],[2,50,24],[4,25,9],[1,134,108],[2,67,43],[2,33,15,2,34,16],[2,33,11,2,34,12],[2,86,68],[4,43,27],[4,43,19],[4,43,15],[2,98,78],[4,49,31],[2,32,14,4,33,15],[4,39,13,1,40,14],[2,121,97],[2,60,38,2,61,39],[4,40,18,2,41,19],[4,40,14,2,41,15],[2,146,116],[3,58,36,2,59,37],[4,36,16,4,37,17],[4,36,12,4,37,13],[2,86,68,2,87,69],[4,69,43,1,70,44],[6,43,19,2,44,20],[6,43,15,2,44,16],[4,101,81],[1,80,50,4,81,51],[4,50,22,4,51,23],[3,36,12,8,37,13],[2,116,92,2,117,93],[6,58,36,2,59,37],[4,46,20,6,47,21],[7,42,14,4,43,15],[4,133,107],[8,59,37,1,60,38],[8,44,20,4,45,21],[12,33,11,4,34,12],[3,145,115,1,146,116],[4,64,40,5,65,41],[11,36,16,5,37,17],[11,36,12,5,37,13],[5,109,87,1,110,88],[5,65,41,5,66,42],[5,54,24,7,55,25],[11,36,12],[5,122,98,1,123,99],[7,73,45,3,74,46],[15,43,19,2,44,20],[3,45,15,13,46,16],[1,135,107,5,136,108],[10,74,46,1,75,47],[1,50,22,15,51,23],[2,42,14,17,43,15],[5,150,120,1,151,121],[9,69,43,4,70,44],[17,50,22,1,51,23],[2,42,14,19,43,15],[3,141,113,4,142,114],[3,70,44,11,71,45],[17,47,21,4,48,22],[9,39,13,16,40,14],[3,135,107,5,136,108],[3,67,41,13,68,42],[15,54,24,5,55,25],[15,43,15,10,44,16],[4,144,116,4,145,117],[17,68,42],[17,50,22,6,51,23],[19,46,16,6,47,17],[2,139,111,7,140,112],[17,74,46],[7,54,24,16,55,25],[34,37,13],[4,151,121,5,152,122],[4,75,47,14,76,48],[11,54,24,14,55,25],[16,45,15,14,46,16],[6,147,117,4,148,118],[6,73,45,14,74,46],[11,54,24,16,55,25],[30,46,16,2,47,17],[8,132,106,4,133,107],[8,75,47,13,76,48],[7,54,24,22,55,25],[22,45,15,13,46,16],[10,142,114,2,143,115],[19,74,46,4,75,47],[28,50,22,6,51,23],[33,46,16,4,47,17],[8,152,122,4,153,123],[22,73,45,3,74,46],[8,53,23,26,54,24],[12,45,15,28,46,16],[3,147,117,10,148,118],[3,73,45,23,74,46],[4,54,24,31,55,25],[11,45,15,31,46,16],[7,146,116,7,147,117],[21,73,45,7,74,46],[1,53,23,37,54,24],[19,45,15,26,46,16],[5,145,115,10,146,116],[19,75,47,10,76,48],[15,54,24,25,55,25],[23,45,15,25,46,16],[13,145,115,3,146,116],[2,74,46,29,75,47],[42,54,24,1,55,25],[23,45,15,28,46,16],[17,145,115],[10,74,46,23,75,47],[10,54,24,35,55,25],[19,45,15,35,46,16],[17,145,115,1,146,116],[14,74,46,21,75,47],[29,54,24,19,55,25],[11,45,15,46,46,16],[13,145,115,6,146,116],[14,74,46,23,75,47],[44,54,24,7,55,25],[59,46,16,1,47,17],[12,151,121,7,152,122],[12,75,47,26,76,48],[39,54,24,14,55,25],[22,45,15,41,46,16],[6,151,121,14,152,122],[6,75,47,34,76,48],[46,54,24,10,55,25],[2,45,15,64,46,16],[17,152,122,4,153,123],[29,74,46,14,75,47],[49,54,24,10,55,25],[24,45,15,46,46,16],[4,152,122,18,153,123],[13,74,46,32,75,47],[48,54,24,14,55,25],[42,45,15,32,46,16],[20,147,117,4,148,118],[40,75,47,7,76,48],[43,54,24,22,55,25],[10,45,15,67,46,16],[19,148,118,6,149,119],[18,75,47,31,76,48],[34,54,24,34,55,25],[20,45,15,61,46,16]],j.getRSBlocks=function(a,b){var c=j.getRsBlockTable(a,b);if(void 0==c)throw new Error("bad rs block @ typeNumber:"+a+"/errorCorrectLevel:"+b);for(var d=c.length/3,e=[],f=0;d>f;f++)for(var g=c[3*f+0],h=c[3*f+1],i=c[3*f+2],k=0;g>k;k++)e.push(new j(h,i));return e},j.getRsBlockTable=function(a,b){switch(b){case d.L:return j.RS_BLOCK_TABLE[4*(a-1)+0];case d.M:return j.RS_BLOCK_TABLE[4*(a-1)+1];case d.Q:return j.RS_BLOCK_TABLE[4*(a-1)+2];case d.H:return j.RS_BLOCK_TABLE[4*(a-1)+3];default:return void 0}},k.prototype={get:function(a){var b=Math.floor(a/8);return 1==(1&this.buffer[b]>>>7-a%8)},put:function(a,b){for(var c=0;b>c;c++)this.putBit(1==(1&a>>>b-c-1))},getLengthInBits:function(){return this.length},putBit:function(a){var b=Math.floor(this.length/8);this.buffer.length<=b&&this.buffer.push(0),a&&(this.buffer[b]|=128>>>this.length%8),this.length++}};var l=[[17,14,11,7],[32,26,20,14],[53,42,32,24],[78,62,46,34],[106,84,60,44],[134,106,74,58],[154,122,86,64],[192,152,108,84],[230,180,130,98],[271,213,151,119],[321,251,177,137],[367,287,203,155],[425,331,241,177],[458,362,258,194],[520,412,292,220],[586,450,322,250],[644,504,364,280],[718,560,394,310],[792,624,442,338],[858,666,482,382],[929,711,509,403],[1003,779,565,439],[1091,857,611,461],[1171,911,661,511],[1273,997,715,535],[1367,1059,751,593],[1465,1125,805,625],[1528,1190,868,658],[1628,1264,908,698],[1732,1370,982,742],[1840,1452,1030,790],[1952,1538,1112,842],[2068,1628,1168,898],[2188,1722,1228,958],[2303,1809,1283,983],[2431,1911,1351,1051],[2563,1989,1423,1093],[2699,2099,1499,1139],[2809,2213,1579,1219],[2953,2331,1663,1273]],o=function(){var a=function(a,b){this._el=a,this._htOption=b};return a.prototype.draw=function(a){function g(a,b){var c=document.createElementNS("http://www.w3.org/2000/svg",a);for(var d in b)b.hasOwnProperty(d)&&c.setAttribute(d,b[d]);return c}var b=this._htOption,c=this._el,d=a.getModuleCount();Math.floor(b.width/d),Math.floor(b.height/d),this.clear();var h=g("svg",{viewBox:"0 0 "+String(d)+" "+String(d),width:"100%",height:"100%",fill:b.colorLight});h.setAttributeNS("http://www.w3.org/2000/xmlns/","xmlns:xlink","http://www.w3.org/1999/xlink"),c.appendChild(h),h.appendChild(g("rect",{fill:b.colorDark,width:"1",height:"1",id:"template"}));for(var i=0;d>i;i++)for(var j=0;d>j;j++)if(a.isDark(i,j)){var k=g("use",{x:String(i),y:String(j)});k.setAttributeNS("http://www.w3.org/1999/xlink","href","#template"),h.appendChild(k)}},a.prototype.clear=function(){for(;this._el.hasChildNodes();)this._el.removeChild(this._el.lastChild)},a}(),p="svg"===document.documentElement.tagName.toLowerCase(),q=p?o:m()?function(){function a(){this._elImage.src=this._elCanvas.toDataURL("image/png"),this._elImage.style.display="block",this._elCanvas.style.display="none"}function d(a,b){var c=this;if(c._fFail=b,c._fSuccess=a,null===c._bSupportDataURI){var d=document.createElement("img"),e=function(){c._bSupportDataURI=!1,c._fFail&&_fFail.call(c)},f=function(){c._bSupportDataURI=!0,c._fSuccess&&c._fSuccess.call(c)};return d.onabort=e,d.onerror=e,d.onload=f,d.src="data:image/gif;base64,iVBORw0KGgoAAAANSUhEUgAAAAUAAAAFCAYAAACNbyblAAAAHElEQVQI12P4//8/w38GIAXDIBKE0DHxgljNBAAO9TXL0Y4OHwAAAABJRU5ErkJggg==",void 0}c._bSupportDataURI===!0&&c._fSuccess?c._fSuccess.call(c):c._bSupportDataURI===!1&&c._fFail&&c._fFail.call(c)}if(this._android&&this._android<=2.1){var b=1/window.devicePixelRatio,c=CanvasRenderingContext2D.prototype.drawImage;CanvasRenderingContext2D.prototype.drawImage=function(a,d,e,f,g,h,i,j){if("nodeName"in a&&/img/i.test(a.nodeName))for(var l=arguments.length-1;l>=1;l--)arguments[l]=arguments[l]*b;else"undefined"==typeof j&&(arguments[1]*=b,arguments[2]*=b,arguments[3]*=b,arguments[4]*=b);c.apply(this,arguments)}}var e=function(a,b){this._bIsPainted=!1,this._android=n(),this._htOption=b,this._elCanvas=document.createElement("canvas"),this._elCanvas.width=b.width,this._elCanvas.height=b.height,a.appendChild(this._elCanvas),this._el=a,this._oContext=this._elCanvas.getContext("2d"),this._bIsPainted=!1,this._elImage=document.createElement("img"),this._elImage.style.display="none",this._el.appendChild(this._elImage),this._bSupportDataURI=null};return e.prototype.draw=function(a){var b=this._elImage,c=this._oContext,d=this._htOption,e=a.getModuleCount(),f=d.width/e,g=d.height/e,h=Math.round(f),i=Math.round(g);b.style.display="none",this.clear();for(var j=0;e>j;j++)for(var k=0;e>k;k++){var l=a.isDark(j,k),m=k*f,n=j*g;c.strokeStyle=l?d.colorDark:d.colorLight,c.lineWidth=1,c.fillStyle=l?d.colorDark:d.colorLight,c.fillRect(m,n,f,g),c.strokeRect(Math.floor(m)+.5,Math.floor(n)+.5,h,i),c.strokeRect(Math.ceil(m)-.5,Math.ceil(n)-.5,h,i)}this._bIsPainted=!0},e.prototype.makeImage=function(){this._bIsPainted&&d.call(this,a)},e.prototype.isPainted=function(){return this._bIsPainted},e.prototype.clear=function(){this._oContext.clearRect(0,0,this._elCanvas.width,this._elCanvas.height),this._bIsPainted=!1},e.prototype.round=function(a){return a?Math.floor(1e3*a)/1e3:a},e}():function(){var a=function(a,b){this._el=a,this._htOption=b};return a.prototype.draw=function(a){for(var b=this._htOption,c=this._el,d=a.getModuleCount(),e=Math.floor(b.width/d),f=Math.floor(b.height/d),g=['<table style="border:0;border-collapse:collapse;">'],h=0;d>h;h++){g.push("<tr>");for(var i=0;d>i;i++)g.push('<td style="border:0;border-collapse:collapse;padding:0;margin:0;width:'+e+"px;height:"+f+"px;background-color:"+(a.isDark(h,i)?b.colorDark:b.colorLight)+';"></td>');g.push("</tr>")}g.push("</table>"),c.innerHTML=g.join("");var j=c.childNodes[0],k=(b.width-j.offsetWidth)/2,l=(b.height-j.offsetHeight)/2;k>0&&l>0&&(j.style.margin=l+"px "+k+"px")},a.prototype.clear=function(){this._el.innerHTML=""},a}();QRCode=function(a,b){if(this._htOption={width:256,height:256,typeNumber:4,colorDark:"#000000",colorLight:"#ffffff",correctLevel:d.H},"string"==typeof b&&(b={text:b}),b)for(var c in b)this._htOption[c]=b[c];"string"==typeof a&&(a=document.getElementById(a)),this._android=n(),this._el=a,this._oQRCode=null,this._oDrawing=new q(this._el,this._htOption),this._htOption.text&&this.makeCode(this._htOption.text)},QRCode.prototype.makeCode=function(a){this._oQRCode=new b(r(a,this._htOption.correctLevel),this._htOption.correctLevel),this._oQRCode.addData(a),this._oQRCode.make(),this._el.title=a,this._oDrawing.draw(this._oQRCode),this.makeImage()},QRCode.prototype.makeImage=function(){"function"==typeof this._oDrawing.makeImage&&(!this._android||this._android>=3)&&this._oDrawing.makeImage()},QRCode.prototype.clear=function(){this._oDrawing.clear()},QRCode.CorrectLevel=d}();
</script>
<style>body{font-family:sans-serif;text-align:center;padding:24px;background:#111;color:#eee}
#qr{background:#fff;padding:16px;display:inline-block;border-radius:12px}
#qr img,#qr canvas{display:block}</style></head><body>
<h2>网易云扫码授权</h2><p id="tip">正在拿二维码…</p><div id="qr"></div>
<p>用网易云音乐 App 扫一扫，扫完在手机上点确认登录</p>
<script>
const key=new URLSearchParams(location.search).get('key')||'';
const H={'x-yieyu-key':key};
async function start(){
  const r=await fetch('/yieyu/v1/accounts/netease/qr/start',{method:'POST',headers:H});
  const j=await r.json();
  if(!j.unikey){document.getElementById('tip').textContent='拿码失败 '+JSON.stringify(j);return;}
  new QRCode(document.getElementById('qr'),{text:'https://music.163.com/login?codekey='+j.unikey,width:240,height:240});
  document.getElementById('tip').textContent='等待扫码…';
  poll();
}
async function poll(){
  const r=await fetch('/yieyu/v1/accounts/netease/qr/check',{method:'POST',headers:H});
  const j=await r.json();
  const tip=document.getElementById('tip');
  if(j.code===803&&j.has_music_u&&j.saved){tip.textContent='授权成功 可以关掉这个页面了';return;}
  if(j.code===803&&j.has_music_u){tip.textContent='授权成功但落盘失败 重启会丢 告诉MAX';return;}
  if(j.code===803){tip.textContent='登录态残缺缺MUSIC_U 刷新页面重新扫';return;}
  if(j.code===802)tip.textContent='已扫码 请在网易云里点确认';
  if(j.code===800){tip.textContent='二维码过期 刷新页面重来';return;}
  setTimeout(()=>poll().catch(()=>setTimeout(poll,3000)),2000);
}
start().catch(e=>{document.getElementById('tip').textContent='拿码失败 '+e+' 刷新页面重试';});
</script></body></html>"##;

async fn auth_status(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> (StatusCode, Json<serde_json::Value>) {
    if !app.token_ok(header_key(&headers)) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"code":401,"msg":"token 不对"})),
        );
    }
    let auth = app.auth.lock().await;
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "state": auth.state,
            "has_cookie": auth.cookie.is_some(),
            "has_music_u": has_music_u(auth.cookie.as_deref()),
            "cookie_source": auth.cookie_source,
            "cookie_keys": cookie_keys(auth.cookie.as_deref()),
        })),
    )
}


/// QQ 扫码开始：ptqrshow 拿二维码图（base64 回前端渲染）+ qrsig 存状态机。
async fn qq_qr_start(State(app): State<Arc<App>>, headers: HeaderMap) -> (StatusCode, Json<serde_json::Value>) {
    if !app.token_ok(header_key(&headers)) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"code":401,"msg":"token 不对"})));
    }
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let url = format!("https://ssl.ptlogin2.qq.com/ptqrshow?appid=716027609&e=2&l=M&s=3&d=72&v=4&t=0.{ts}&daid=383&pt_3rd_aid=100497308");
    let resp = app.http.get(&url).header("User-Agent", UA).header("Referer", "https://y.qq.com/").send().await;
    let Ok(resp) = resp else { return (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"code":502,"msg":"拿码失败"}))); };
    let qrsig = resp.headers().get_all(reqwest::header::SET_COOKIE).iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| cookie_value(c, "qrsig"));
    let bytes = resp.bytes().await.unwrap_or_default();
    use base64::Engine;
    let img = base64::engine::general_purpose::STANDARD.encode(&bytes);
    match qrsig {
        Some(sig) if !bytes.is_empty() => {
            let mut q = app.qq.lock().await;
            q.state = AuthState::WaitingScan;
            q.qrsig = Some(sig);
            (StatusCode::OK, Json(serde_json::json!({"code":200,"state":"waiting_scan","qr_png_base64":img})))
        }
        _ => (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"code":502,"msg":"拿码失败"}))),
    }
}

/// QQ 扫码轮询：ptqrlogin 66 待扫/67 待确认/65 过期/0 成功换 cookie 持久化。
async fn qq_qr_check(State(app): State<Arc<App>>, headers: HeaderMap) -> (StatusCode, Json<serde_json::Value>) {
    if !app.token_ok(header_key(&headers)) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"code":401,"msg":"token 不对"})));
    }
    let qrsig = { let q = app.qq.lock().await; q.qrsig.clone() };
    let Some(qrsig) = qrsig else {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"code":400,"msg":"先 qr/start"})));
    };
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let url = format!("https://ssl.ptlogin2.qq.com/ptqrlogin?u1=https%3A%2F%2Fy.qq.com%2F&ptqrtoken={}&ptredirect=0&h=1&t=1&g=1&from_ui=1&ptlang=2052&action=0-0-{ts}&js_ver=20102616&js_type=1&login_sig=&pt_uistyle=40&aid=716027609&daid=383&pt_3rd_aid=100497308&has_onekey=1", ptqrtoken(&qrsig));
    let resp = app.http.get(&url).header("User-Agent", UA).header("Referer", "https://y.qq.com/")
        .header("Cookie", format!("qrsig={qrsig}")).send().await;
    let Ok(resp) = resp else { return (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"code":502,"msg":"轮询失败"}))); };
    let text = resp.text().await.unwrap_or_default();
    // ptuiCB('66','0','','0','...','') 形态，取第一个引号内数字与成功跳转地址。
    let fields: Vec<&str> = text.split(|c| c == '\'' || c == '"').collect();
    let code: i64 = fields.iter().find_map(|v| v.trim().parse::<i64>().ok()).unwrap_or(-1);
    if code != 0 {
        let mut q = app.qq.lock().await;
        q.state = match code { 66 => AuthState::WaitingScan, 67 => AuthState::WaitingConfirm, 65 => AuthState::Expired, _ => AuthState::Failed };
        return (StatusCode::OK, Json(serde_json::json!({"code":code,"state":q.state,"body_len":text.len()})));
    }
    let jump = fields.iter().find(|f| f.starts_with("http")).map(|f| f.to_string()).unwrap_or_default();
    // 跟 check_sig 换登录 cookie（不跟重定向，收 Set-Cookie）。
    let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15)).build().unwrap_or_else(|_| app.http.clone());
    let mut cookies: Vec<String> = vec![];
    if let Ok(resp) = client.get(&jump).header("User-Agent", UA).header("Referer", "https://y.qq.com/").send().await {
        cookies = resp.headers().get_all(reqwest::header::SET_COOKIE).iter()
            .filter_map(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or("").to_string())
            .filter(|s| s.contains('=')).collect();
    }
    if cookies.is_empty() {
        return (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"code":502,"msg":"换 cookie 失败"})));
    }
    let joined = cookies.join("; ");
    if let Some(path) = qq_cookie_file() { save_cookie_file(&path, &joined); }
    let mut q = app.qq.lock().await;
    q.uin = cookie_value(&joined, "uin").map(|u| u.trim_start_matches('o').trim_start_matches('0').to_string());
    q.cookie = Some(joined);
    q.state = AuthState::Authorized;
    (StatusCode::OK, Json(serde_json::json!({"code":0,"state":q.state,"has_cookie":true})))
}

async fn qq_qr_page() -> axum::response::Html<&'static str> { axum::response::Html(QQ_QR_PAGE) }

const QQ_QR_PAGE: &str = r#"<!doctype html><html lang="zh"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>夜雨解析 QQ音乐扫码</title>
<style>body{font-family:sans-serif;text-align:center;padding:24px;background:#111;color:#eee}
#qr{background:#fff;padding:16px;display:inline-block;border-radius:12px}</style></head><body>
<h2>QQ音乐扫码授权</h2><p id="tip">正在拿二维码…</p><div id="qr"></div>
<p>用手机 QQ 扫一扫，扫完点确认登录</p>
<script>
const key=new URLSearchParams(location.search).get('key')||'';
const H={'x-yieyu-key':key};
async function start(){
  const r=await fetch('/yieyu/v1/accounts/qq/qr/start',{method:'POST',headers:H});
  const j=await r.json();
  if(!j.qr_png_base64){document.getElementById('tip').textContent='拿码失败 '+JSON.stringify(j);return;}
  document.getElementById('qr').innerHTML='<img width="240" src="data:image/png;base64,'+j.qr_png_base64+'">';
  document.getElementById('tip').textContent='等待扫码…';
  poll();
}
async function poll(){
  const r=await fetch('/yieyu/v1/accounts/qq/qr/check',{method:'POST',headers:H});
  const j=await r.json();
  const tip=document.getElementById('tip');
  if(j.code===0){tip.textContent='授权成功 可以关掉这个页面了';return;}
  if(j.code===67)tip.textContent='已扫码 请点确认登录';
  if(j.code===65){tip.textContent='二维码过期 刷新页面重来';return;}
  setTimeout(poll,2000);
}
start();
</script></body></html>"#;

async fn qq_auth_status(State(app): State<Arc<App>>, headers: HeaderMap) -> (StatusCode, Json<serde_json::Value>) {
    if !app.token_ok(header_key(&headers)) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"code":401,"msg":"token 不对"})));
    }
    let q = app.qq.lock().await;
    (StatusCode::OK, Json(serde_json::json!({"state":q.state,"has_cookie":q.cookie.is_some()})))
}

/// cookie 保活：授权后每 6 小时刷新一次登录态，失败不降级匿名硬撑、如实标 Failed。
async fn keepalive(app: Arc<App>) {
    loop {
        tokio::time::sleep(Duration::from_secs(6 * 3600)).await;
        let cookie = app.cookie().await;
        let Some(cookie) = cookie.filter(|c| has_music_u(Some(c))) else { continue };
        let ok = app
            .http
            .get("https://music.163.com/api/login/token/refresh")
            .header("User-Agent", UA)
            .header("Referer", "https://music.163.com/")
            .header("Cookie", cookie)
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        let mut auth = app.auth.lock().await;
        if ok {
            auth.last_refresh = Some(Instant::now());
        } else {
            auth.state = AuthState::Failed;
        }
    }
}


// ---------- 面板 admin + 密钥分发（主密钥鉴权，普通密钥只解析） ----------
fn default_role() -> String { "guest".into() }
fn default_daily() -> u64 { 600 }
/// 一人一钥匙：role=guest 客人（音质封顶high、不触发永久存、每日600次/2GB）；
/// role=owner 主人（全音质、可触发永久存）。旧 keys.json 无新字段时默认 guest/600。
#[derive(Clone, Serialize, Deserialize)]
struct ApiKey { id: String, name: String, hash: String, rate_per_minute: u32,
    expires_at: i64, created_at: i64, revoked: bool, used_today: u64, used_day: i64,
    #[serde(default = "default_role")] role: String,
    #[serde(default = "default_daily")] daily_limit: u64,
    #[serde(default)] bytes_today: u64,
    #[serde(default)] bytes_day: i64 }

/// 解析鉴权结果：kid 是限流/签名/计数的键，永不用明文钥匙当键。
#[derive(Clone)]
struct AuthInfo { limit: u32, kid: String, role: String, daily_limit: u64 }
impl AuthInfo {
    fn is_guest(&self) -> bool { self.role == "guest" }
}

/// 客人音质封顶 high：studio/lossless 请求降到 high，其余原样。纯函数单测锁死。
pub fn guest_capped_quality<'a>(role: &str, quality: &'a str) -> &'a str {
    match (role, quality) {
        ("guest", "studio" | "lossless") => "high",
        _ => quality,
    }
}

/// 缓存签名短链：sig=sha256(密钥:缓存id:钥匙id:过期秒)，真钥匙不出查询串。
pub fn cache_sig(secret: &str, cache_id: &str, kid: &str, exp: i64) -> String {
    sha256_hex(format!("{secret}:{cache_id}:{kid}:{exp}").as_bytes())
}
pub fn cache_sig_ok(secret: &str, cache_id: &str, kid: &str, exp: i64, sig: &str, now: i64) -> bool {
    exp > now && sig.len() == 64 && cache_sig(secret, cache_id, kid, exp) == sig
}
#[derive(Default)]
struct Stats { total: u64, ok: u64, day: i64, today: u64, today_ok: u64 }
#[derive(Clone, Serialize)]
struct LogEntry { ts: i64, platform: String, quality: String, ok: bool, ms: u64, bytes: i64,
    title: String, class: String, detail: Vec<String> }

fn now_secs() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) }
fn keys_file() -> String { std::env::var("KEYS_FILE").unwrap_or_else(|_| "/opt/yieyu-music-rust-api/keys.json".into()) }
fn load_keys() -> Vec<ApiKey> {
    std::fs::read_to_string(keys_file()).ok()
        .and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}
fn save_keys(keys: &[ApiKey]) {
    if let Ok(t) = serde_json::to_string(keys) { save_cookie_file(&keys_file(), &t); }
}
fn rand_hex(n: usize) -> String {
    use std::io::Read;
    let mut buf = vec![0u8; n];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") { let _ = f.read_exact(&mut buf); }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}
/// SHA-256 自有实现，密钥只存哈希不存明文。
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2];
    let mut h: [u32; 8] = [0x6a09e667,0xbb67ae85,0x3c6ef372,0xa54ff53a,0x510e527f,0x9b05688c,0x1f83d9ab,0x5be0cd19];
    let mut msg = data.to_vec();
    let bitlen = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 { msg.push(0); }
    msg.extend_from_slice(&bitlen.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 { w[i] = u32::from_be_bytes([chunk[i*4],chunk[i*4+1],chunk[i*4+2],chunk[i*4+3]]); }
        for i in 16..64 {
            let s0 = w[i-15].rotate_right(7) ^ w[i-15].rotate_right(18) ^ (w[i-15] >> 3);
            let s1 = w[i-2].rotate_right(17) ^ w[i-2].rotate_right(19) ^ (w[i-2] >> 10);
            w[i] = w[i-16].wrapping_add(s0).wrapping_add(w[i-7]).wrapping_add(s1);
        }
        let (mut a,mut b,mut c,mut d,mut e,mut f,mut g,mut hh) = (h[0],h[1],h[2],h[3],h[4],h[5],h[6],h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g; g = f; f = e; e = d.wrapping_add(t1); d = c; c = b; b = a; a = t1.wrapping_add(t2);
        }
        for (i, v) in [a,b,c,d,e,f,g,hh].iter().enumerate() { h[i] = h[i].wrapping_add(*v); }
    }
    h.iter().map(|v| format!("{v:08x}")).collect()
}

impl App {
    fn master_ok(&self, key: Option<&str>) -> bool { self.token_ok(key) }
    /// 解析鉴权：主密钥/APP_TOKEN/未吊销未过期的分发密钥。
    /// 只验身份不计数：计数只在解析入口做，拉流分段请求不刷次数、不写钥匙文件。
    async fn resolve_auth(&self, key: Option<&str>) -> Option<AuthInfo> {
        if self.public_token.is_none() {
            // Termux 本机没设主密钥：默认就能用，身份记 anon（主人权限）。
            return Some(AuthInfo { limit: self.rate_per_minute, kid: "anon".into(),
                role: "owner".into(), daily_limit: 0 });
        }
        if self.master_ok(key) {
            return Some(AuthInfo { limit: self.rate_per_minute, kid: "master".into(),
                role: "owner".into(), daily_limit: 0 });
        }
        if self.app_token.as_deref().is_some_and(|t| key == Some(t)) {
            return Some(AuthInfo { limit: self.rate_per_minute, kid: "app".into(),
                role: "owner".into(), daily_limit: 0 });
        }
        let key = key?;
        let hash = sha256_hex(key.as_bytes());
        let keys = self.keys.lock().await;
        let now = now_secs();
        let found = keys.iter().find(|k| k.hash == hash && !k.revoked && k.expires_at > now)?;
        Some(AuthInfo { limit: found.rate_per_minute, kid: found.id.clone(),
            role: found.role.clone(), daily_limit: found.daily_limit })
    }
    /// 每日解析计数：只对分发钥匙计，超 daily_limit 回 false。主人/主密钥 daily_limit=0 不封顶。
    async fn count_resolve(&self, auth: &AuthInfo) -> bool {
        if auth.daily_limit == 0 { return true; }
        let mut keys = self.keys.lock().await;
        let day = now_secs() / 86400;
        let Some(k) = keys.iter_mut().find(|k| k.id == auth.kid) else { return false };
        if k.used_day != day { k.used_day = day; k.used_today = 0; }
        if k.used_today >= auth.daily_limit { return false; }
        k.used_today += 1;
        save_keys(&keys);
        true
    }
    /// 签名短链验钥匙id仍有效（吊销/过期后旧签名链立即作废）；master/app/anon 放行。
    async fn kid_alive(&self, kid: &str) -> Option<String> {
        match kid {
            "master" | "app" | "anon" => Some("owner".into()),
            _ => {
                let keys = self.keys.lock().await;
                let now = now_secs();
                keys.iter().find(|k| k.id == kid && !k.revoked && k.expires_at > now)
                    .map(|k| k.role.clone())
            }
        }
    }
    /// 客人每日拉流流量帽2GB：只记内存不写文件，重启清零（防批量下载够用）。
    async fn charge_bytes(&self, kid: &str, role: &str, len: u64) -> bool {
        if role != "guest" { return true; }
        let mut keys = self.keys.lock().await;
        let day = now_secs() / 86400;
        let Some(k) = keys.iter_mut().find(|k| k.id == kid) else { return false };
        if k.bytes_day != day { k.bytes_day = day; k.bytes_today = 0; }
        if k.bytes_today.saturating_add(len) > 2_000_000_000 { return false; }
        k.bytes_today += len;
        true
    }
    async fn record(&self, platform: &str, quality: &str, ok: bool, ms: u64, bytes: i64,
        title: &str, detail: &[String]) {
        let day = now_secs() / 86400;
        let mut st = self.stats.lock().await;
        if st.day != day { st.day = day; st.today = 0; st.today_ok = 0; }
        st.total += 1; st.today += 1;
        if ok { st.ok += 1; st.today_ok += 1; }
        drop(st);
        let mut logs = self.logs.lock().await;
        logs.push(LogEntry { ts: now_secs(), platform: platform.into(), quality: quality.into(), ok, ms, bytes,
            title: title.into(), class: if ok { "ok".into() } else { classify(detail).into() },
            detail: detail.to_vec() });
        let excess = logs.len().saturating_sub(500); if excess > 0 { logs.drain(0..excess); }
    }
}

fn admin_fail() -> (StatusCode, Json<serde_json::Value>) {
    (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"ok":false,"error":{"code":"YIEYU_UNAUTHORIZED","message":"主密钥不对"}})))
}
fn rss_mb() -> f64 {
    std::fs::read_to_string("/proc/self/status").ok()
        .and_then(|t| t.lines().find(|l| l.starts_with("VmRSS")).map(|l| l.to_string()))
        .and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse::<f64>().ok()))
        .map(|kb| kb / 1024.0).unwrap_or(0.0)
}

async fn admin_status(State(app): State<Arc<App>>, headers: HeaderMap) -> (StatusCode, Json<serde_json::Value>) {
    if !app.master_ok(header_key(&headers)) { return admin_fail(); }
    let st = app.stats.lock().await;
    let (today, today_ok) = (st.today, st.today_ok);
    drop(st);
    let cookies = app.cookies.lock().await;
    let platforms: Vec<_> = COOKIE_PLATFORMS.iter().map(|p| serde_json::json!({
        "platform": p, "account": cookies.contains_key(*p)
    })).collect();
    drop(cookies);
    let (cache_songs, cache_bytes, cache_hits) = app.cache.stats().await;
    (StatusCode::OK, Json(serde_json::json!({
        "ok": true, "service": "yieyu-music-rust-api", "protocol": "yieyu/v1",
        "version": env!("CARGO_PKG_VERSION"), "uptime_seconds": app.started.elapsed().as_secs(),
        "memory_mb": (rss_mb() * 10.0).round() / 10.0,
        "today_resolves": today, "today_ok": today_ok,
        "success_rate": if today > 0 { today_ok as f64 / today as f64 } else { 1.0 },
        "platforms": platforms,
        "has_cdk": app.golden_key.lock().await.is_some(),
        "netease_has_music_u": has_music_u(app.auth.lock().await.cookie.as_deref()),
        "cache_songs": cache_songs, "cache_bytes": cache_bytes,
        "cache_hits": cache_hits, "cache_max_bytes": app.cache.max_bytes,
    })))
}

#[derive(Deserialize)]
struct NewKey { name: String, rate_per_minute: Option<u32>, expires_days: Option<i64>,
    role: Option<String>, daily_limit: Option<u64> }

/// 一人一份预填落雪脚本：钥匙只进这一份，泄漏吊销这一把重发。
/// 客人版只声明128k/320k（服务端封顶high），主人版全音质。模板与现行脚本同形，
/// body 传对象（宿主自己 stringify，传字符串二次编码422的坑别再踩）。
pub fn prefilled_script(name: &str, key: &str, base: &str, role: &str) -> String {
    let qualitys = if role == "owner" { "['128k', '320k', 'flac', 'flac24bit']" }
        else { "['128k', '320k']" };
    format!(r#"/**
 * @name 夜雨解析-{name}
 * @description 夜雨自有解析 一人一钥匙预填 导入即用
 * @version 2.0.0
 * @author 夜雨
 */
const KEY = '{key}'
const API = '{base}/yieyu/v1/resolve'
const QUALITYS = {qualitys}
const PLATFORM = {{ wy: 'netease', kg: 'kugou', kw: 'kuwo', tx: 'qq', mg: 'migu' }}
const QUALITY = {{ flac24bit: 'studio', flac: 'lossless', '320k': 'high', '128k': 'standard' }}
const {{ EVENT_NAMES, request, on, send }} = globalThis.lx
const trackIdOf = (source, info) => {{
  if (source === 'kg') return [info.hash, info.albumId || info.album_id].filter(Boolean).join('|')
  if (source === 'mg') return [info.copyrightId, info.songmid || info.contentId].filter(Boolean).join('|')
  return String(info.songmid || info.copyrightId || info.hash || info.id || '')
}}
const durationOf = (info) => {{
  const direct = Number(info.duration || 0)
  if (direct > 0) return Math.round(direct)
  const parts = String(info.interval || '').split(':').map(Number)
  return parts.length === 2 && parts.every(Number.isFinite) ? parts[0] * 60 + parts[1] : 0
}}
const musicUrl = (source, info, quality) => new Promise((resolve, reject) => {{
  const trackId = trackIdOf(source, info)
  if (!PLATFORM[source] || !trackId) return reject(new Error('平台或歌曲ID不对'))
  request(API, {{
    method: 'POST',
    timeout: 19000,
    headers: {{ 'Content-Type': 'application/json', 'x-yieyu-key': KEY }},
    body: {{
      platform: PLATFORM[source],
      track_id: trackId,
      quality: QUALITY[quality] || 'high',
      duration_seconds: durationOf(info),
      title: info.name || '',
      artist: Array.isArray(info.singer) ? info.singer.join('/') : (info.singer || ''),
    }},
  }}, (err, resp) => {{
    if (err) return reject(err)
    let data = resp.body
    try {{ data = typeof data === 'string' ? JSON.parse(data) : data }} catch (e) {{ return reject(new Error('服务端回了非JSON status=' + resp.statusCode)) }}
    if (data && data.ok && data.stream && data.stream.url) return resolve(data.stream.url)
    reject(new Error((data && data.error && data.error.message) || '夜雨解析没拿到能播的链'))
  }})
}})
on(EVENT_NAMES.request, ({{ source, action, info }}) => {{
  if (action !== 'musicUrl') return Promise.reject(new Error('暂不支持这个操作'))
  return musicUrl(source, info.musicInfo, info.type)
}})
const src = (name) => ({{ name, type: 'music', actions: ['musicUrl'], qualitys: QUALITYS }})
send(EVENT_NAMES.inited, {{
  status: true,
  openDevTools: false,
  sources: {{
    wy: src('网易云'), kg: src('酷狗'), kw: src('酷我'),
    tx: src('QQ音乐'), mg: src('咪咕'),
  }},
}})
"#)
}

async fn admin_keys_list(State(app): State<Arc<App>>, headers: HeaderMap) -> (StatusCode, Json<serde_json::Value>) {
    if !app.master_ok(header_key(&headers)) { return admin_fail(); }
    let keys = app.keys.lock().await;
    (StatusCode::OK, Json(serde_json::json!({"ok":true,"keys":keys.iter().map(|k| serde_json::json!({
        "id":k.id,"name":k.name,"rate_per_minute":k.rate_per_minute,"expires_at":k.expires_at,
        "created_at":k.created_at,"revoked":k.revoked,"used_today":k.used_today,
        "role":k.role,"daily_limit":k.daily_limit,"bytes_today":k.bytes_today})).collect::<Vec<_>>()})))
}

async fn admin_keys_create(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<NewKey>)
    -> (StatusCode, Json<serde_json::Value>) {
    if !app.master_ok(header_key(&headers)) { return admin_fail(); }
    let plain = format!("yieyu_{}", rand_hex(24));
    let now = now_secs();
    let role = if req.role.as_deref() == Some("owner") { "owner" } else { "guest" }.to_string();
    let entry = ApiKey { id: rand_hex(6), name: req.name.clone(), hash: sha256_hex(plain.as_bytes()),
        rate_per_minute: req.rate_per_minute.unwrap_or(30).clamp(1, 600),
        expires_at: now + req.expires_days.unwrap_or(30).clamp(1, 3650) * 86400,
        created_at: now, revoked: false, used_today: 0, used_day: now / 86400,
        daily_limit: req.daily_limit.unwrap_or(if role == "owner" { 0 } else { 600 }),
        role: role.clone(), bytes_today: 0, bytes_day: now / 86400 };
    let id = entry.id.clone();
    let mut keys = app.keys.lock().await;
    keys.push(entry);
    save_keys(&keys);
    drop(keys);
    // 建钥匙顺手生成一人一份预填脚本：地址取 PUBLIC_BASE_URL，缺省按请求 Host 拼。
    let base = std::env::var("PUBLIC_BASE_URL").ok().filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("http://{}",
            headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("47.93.170.110:18083")));
    let script = prefilled_script(&req.name, &plain, base.trim_end_matches('/'), &role);
    (StatusCode::OK, Json(serde_json::json!({"ok":true,"id":id,"name":req.name,"key":plain,
        "role":role,"claim_qr": format!("yieyu://claim?key={plain}"),
        "script_filename": format!("yieyu-{}.js", req.name), "script": script})))
}

async fn admin_keys_revoke(State(app): State<Arc<App>>, headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>) -> (StatusCode, Json<serde_json::Value>) {
    if !app.master_ok(header_key(&headers)) { return admin_fail(); }
    let mut keys = app.keys.lock().await;
    let mut hit = false;
    for k in keys.iter_mut() { if k.id == id { k.revoked = true; hit = true; } }
    save_keys(&keys);
    (StatusCode::OK, Json(serde_json::json!({"ok":hit})))
}

#[derive(Deserialize)]
struct CookieIn { platform: String, cookie: String }
/// 面板填 cookie：只回 has_cookie 不回值；空串=清除。落 600 文件+内存即时生效。
async fn admin_cookies_list(State(app): State<Arc<App>>, headers: HeaderMap) -> (StatusCode, Json<serde_json::Value>) {
    if !app.master_ok(header_key(&headers)) { return admin_fail(); }
    let cookies = app.cookies.lock().await;
    (StatusCode::OK, Json(serde_json::json!({"ok":true,"platforms":COOKIE_PLATFORMS.iter().map(|p|
        serde_json::json!({"platform":p,"has_cookie":cookies.contains_key(*p),
            "has_music_u":has_music_u(cookies.get(*p).map(|c| c.as_str()))})).collect::<Vec<_>>()})))
}
async fn admin_cookies_set(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<CookieIn>)
    -> (StatusCode, Json<serde_json::Value>) {
    if !app.master_ok(header_key(&headers)) { return admin_fail(); }
    let platform = req.platform.trim().to_string();
    if cookie_env_prefix(&platform).is_none() {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok":false,"error":{"code":"YIEYU_BAD_PLATFORM","message":"平台不对"}})));
    }
    let cookie = req.cookie.trim().to_string();
    // 网易残缺 cookie 不许盖掉已有完整登录态；空串清除仍放行。
    if platform == "netease" && !cookie.is_empty() && !has_music_u(Some(&cookie))
        && has_music_u(app.auth.lock().await.cookie.as_deref()) {
        return (StatusCode::OK, Json(serde_json::json!({"ok":true,"platform":platform,
            "has_cookie":true,"has_music_u":true,"kept_complete":true})));
    }
    if let Some(path) = platform_cookie_file(&platform) {
        if cookie.is_empty() { let _ = std::fs::remove_file(&path); }
        else { save_cookie_file(&path, &cookie); }
    }
    {
        let mut cookies = app.cookies.lock().await;
        if cookie.is_empty() { cookies.remove(&platform); } else { cookies.insert(platform.clone(), cookie.clone()); }
    }
    if platform == "netease" {
        // 与扫码落同一文件，重启后两边读到同一份登录态。
        if cookie.is_empty() { let _ = std::fs::remove_file(cookie_file()); }
        else { save_cookie_file(&cookie_file(), &cookie); }
        let mut a = app.auth.lock().await;
        a.cookie_source = if cookie.is_empty() { "none" } else { "admin" };
        a.cookie = if cookie.is_empty() { None } else { Some(cookie.clone()) };
        a.state = if has_music_u(Some(&cookie)) { AuthState::Authorized } else { AuthState::Idle };
    }
    if platform == "qq" {
        let mut q = app.qq.lock().await;
        q.uin = cookie_value(&cookie, "uin").map(|u| u.trim_start_matches('o').trim_start_matches('0').to_string());
        q.cookie = if cookie.is_empty() { None } else { Some(cookie.clone()) };
        q.state = if cookie.is_empty() { AuthState::Idle } else { AuthState::Authorized };
    }
    (StatusCode::OK, Json(serde_json::json!({"ok":true,"platform":platform,
        "has_cookie":!cookie.is_empty(),"has_music_u":has_music_u(Some(&cookie))})))
}
#[derive(Deserialize)]
struct CdkIn { cdk: String }
/// 填 CDK：只回 has_cdk 不回值；空串=清除。落 600 文件+内存即时生效，重启自动加载。
async fn admin_golden_list(State(app): State<Arc<App>>, headers: HeaderMap) -> (StatusCode, Json<serde_json::Value>) {
    if !app.master_ok(header_key(&headers)) { return admin_fail(); }
    (StatusCode::OK, Json(serde_json::json!({"ok":true,"has_cdk":app.golden_key.lock().await.is_some()})))
}
async fn admin_golden_set(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<CdkIn>)
    -> (StatusCode, Json<serde_json::Value>) {
    if !app.master_ok(header_key(&headers)) { return admin_fail(); }
    let cdk = req.cdk.trim().to_string();
    let path = golden_cdk_file();
    if cdk.is_empty() { let _ = std::fs::remove_file(&path); }
    else { save_cookie_file(&path, &cdk); }
    *app.golden_key.lock().await = if cdk.is_empty() { None } else { Some(cdk.clone()) };
    (StatusCode::OK, Json(serde_json::json!({"ok":true,"has_cdk":!cdk.is_empty()})))
}

/// 服务端填入页（不出 APK）：页面本身不含任何密钥，主密钥在页面里填，
/// JS 带 x-yieyu-key 调 admin 接口填 CDK / 各平台 CK，填一次落 600 文件永久用。
async fn admin_fill_page() -> axum::response::Html<&'static str> {
    axum::response::Html(FILL_PAGE)
}
const FILL_PAGE: &str = r#"<!doctype html><html lang="zh"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>夜雨解析填入</title>
<style>body{font-family:sans-serif;margin:20px;max-width:560px}input,select,button{width:100%;padding:12px;margin:6px 0;box-sizing:border-box;font-size:16px}button{background:#111;color:#fff;border:0;border-radius:12px}#msg{white-space:pre-wrap}</style></head>
<body><h2>夜雨解析填入（填一次永久用）</h2>
<label>主密钥</label><input id="master" type="password" autocomplete="off">
<button onclick="status()">看状态</button>
<h3>金标 CDK</h3><input id="cdk" type="password" placeholder="自己的 CDK/authst" autocomplete="off">
<button onclick="saveCdk()">保存 CDK</button><button onclick="clearCdk()">清除 CDK</button>
<h3>一人一钥匙（建完出预填脚本）</h3><input id="kname" placeholder="给谁的 比如小明">
<select id="krole"><option value="guest">客人 封顶320k不落盘</option><option value="owner">主人 全音质可落盘</option></select>
<button onclick="makeKey()">建钥匙出脚本</button><textarea id="kscript" rows="6" style="width:100%" readonly></textarea>
<button onclick="dlScript()">下载脚本文件</button>
<h3>平台 CK</h3><select id="plat"><option>netease</option><option>kuwo</option><option>kugou</option><option>migu</option><option>bilibili</option><option>qq</option></select>
<input id="ck" type="password" placeholder="自己的 CK/cookie" autocomplete="off">
<button onclick="saveCk()">保存 CK</button><button onclick="clearCk()">清除 CK</button>
<pre id="msg"></pre><script>
const H=()=>({'x-yieyu-key':document.getElementById('master').value,'Content-Type':'application/json'});
const show=t=>document.getElementById('msg').textContent=t;
async function call(path,body){const r=await fetch(path,{method:body?'POST':'GET',headers:H(),body:body?JSON.stringify(body):undefined});show(r.status+' '+await r.text());}
const status=()=>call('/yieyu/v1/admin/status');
const saveCdk=()=>call('/yieyu/v1/admin/golden',{cdk:document.getElementById('cdk').value});
const clearCdk=()=>call('/yieyu/v1/admin/golden',{cdk:''});
const saveCk=()=>call('/yieyu/v1/admin/cookies',{platform:document.getElementById('plat').value,cookie:document.getElementById('ck').value});
const clearCk=()=>call('/yieyu/v1/admin/cookies',{platform:document.getElementById('plat').value,cookie:''});
let kfile='yieyu.js';
async function makeKey(){const r=await fetch('/yieyu/v1/admin/keys',{method:'POST',headers:H(),body:JSON.stringify({name:document.getElementById('kname').value||'guest',role:document.getElementById('krole').value})});const d=await r.json();show(r.status+' id='+(d.id||'')+' role='+(d.role||''));document.getElementById('kscript').value=d.script||JSON.stringify(d);kfile=d.script_filename||kfile;}
function dlScript(){const t=document.getElementById('kscript').value;if(!t)return;const a=document.createElement('a');a.href=URL.createObjectURL(new Blob([t],{type:'text/javascript'}));a.download=kfile;a.click();}
</script></body></html>"#;

async fn admin_logs(State(app): State<Arc<App>>, headers: HeaderMap) -> (StatusCode, Json<serde_json::Value>) {
    if !app.master_ok(header_key(&headers)) { return admin_fail(); }
    let logs = app.logs.lock().await;
    (StatusCode::OK, Json(serde_json::json!({"ok":true,"logs":logs.iter().rev().take(100).collect::<Vec<_>>()})))
}

/// 真字节自测：六平台各一首免费歌，拿到链再 Range 拉 64KB 验字节。
async fn admin_selftest(State(app): State<Arc<App>>, headers: HeaderMap) -> (StatusCode, Json<serde_json::Value>) {
    if !app.master_ok(header_key(&headers)) { return admin_fail(); }
    let cases: [(&str, &str, Option<i64>); 6] = [
        ("netease", "3343236872", None), ("kuwo", "477212418", None),
        ("kugou", "", None), ("migu", "", None),
        ("bilibili", "BV1GJ411x7h7", None), ("qq", "001zgoLn3UZwoX", Some(263)),
    ];
    let mut out = Vec::new();
    for (platform, id, dur) in cases {
        if id.is_empty() {
            out.push(serde_json::json!({"platform":platform,"ok":false,"note":"验收歌id待补","bytes":0,"ms":0}));
            continue;
        }
        let t = Instant::now();
        let (chain, _detail) = app.golden_resolve(platform, id, "128k", None, None, dur).await;
        let (ok, bytes, pulled) = match &chain {
            Some(c) => {
                let mut req = app.http.get(&c.url).header("Range", "bytes=0-65535").header("User-Agent", UA);
                if platform == "bilibili" { req = req.header("Referer", "https://www.bilibili.com/"); }
                let pulled = match req.send().await {
                    Ok(r) => r.bytes().await.map(|b| b.len()).unwrap_or(0),
                    Err(_) => 0,
                };
                (pulled > 0, c.size, pulled)
            }
            None => (false, 0, 0),
        };
        out.push(serde_json::json!({"platform":platform,"ok":ok,"bytes":bytes,"pulled":pulled,"ms":t.elapsed().as_millis() as u64}));
    }
    (StatusCode::OK, Json(serde_json::json!({"ok":true,"results":out})))
}

#[tokio::main]
async fn main() {
    let app = Arc::new(App {
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("http client"),
        auth: Mutex::new(Auth::new()),
        qq: Mutex::new(QqAuth::new()),
        cookies: Mutex::new(COOKIE_PLATFORMS.iter().filter_map(|p| load_platform_cookie(p).map(|c| (p.to_string(), c))).collect()),
        probe: Mutex::new(ProbeCache::default()),
        public_token: std::env::var("PUBLIC_TOKEN").ok().filter(|s| !s.is_empty()),
        app_token: std::env::var("APP_TOKEN").ok().filter(|s| !s.is_empty()),
        // 金标网关地址出厂预置（remote/config.json 与 App 构建默认值同源），环境变量可覆盖；卡密无预置
        golden_base: Some(std::env::var("GOLDEN_GATEWAY_BASE").ok().filter(|s| !s.is_empty())
            .unwrap_or_else(|| "https://c.wwwweb.top".to_string())),
        golden_key: Mutex::new(load_golden_cdk()),
        rate: Mutex::new(HashMap::new()),
        started: Instant::now(),
        stats: Mutex::new(Stats::default()),
        logs: Mutex::new(Vec::new()),
        keys: Mutex::new(load_keys()),
        cache: SongCache::new(),
        rate_per_minute: std::env::var("RATE_LIMIT_PER_MINUTE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(90),
        sign_secret: std::env::var("CACHE_SIGN_SECRET").ok().filter(|s| !s.is_empty())
            .unwrap_or_else(|| rand_hex(32)),
        stream_sem: Arc::new(tokio::sync::Semaphore::new(32)),
        stream_counts: Arc::new(Mutex::new(HashMap::new())),
    });
    tokio::spawn(keepalive(app.clone()));
    let router = Router::new()
        .route("/yieyu/v1/health", get(health))
        .route("/yieyu/v1/resolve", post(resolve_handler))
        .route("/api/v0/url/{source}/{id}/{quality}", get(lx_url_handler))
        .route("/yieyu/v1/cache/{id}", get(cache_handler))
        .route("/yieyu/v1/accounts/netease/qr/start", post(qr_start))
        .route("/yieyu/v1/accounts/netease/qr/check", post(qr_check))
        .route("/yieyu/v1/accounts/netease/status", get(auth_status))
        .route("/yieyu/v1/accounts/netease/qr/page", get(qr_page))
        .route("/yieyu/v1/accounts/qq/qr/start", post(qq_qr_start))
        .route("/yieyu/v1/accounts/qq/qr/check", post(qq_qr_check))
        .route("/yieyu/v1/accounts/qq/status", get(qq_auth_status))
        .route("/yieyu/v1/accounts/qq/qr/page", get(qq_qr_page))
        .route("/yieyu/v1/admin/status", get(admin_status))
        .route("/yieyu/v1/admin/selftest", post(admin_selftest))
        .route("/yieyu/v1/admin/keys", get(admin_keys_list).post(admin_keys_create))
        .route("/yieyu/v1/admin/keys/{id}/revoke", post(admin_keys_revoke))
        .route("/yieyu/v1/admin/logs", get(admin_logs))
        .route("/yieyu/v1/admin/cookies", get(admin_cookies_list).post(admin_cookies_set))
        .route("/yieyu/v1/admin/golden", get(admin_golden_list).post(admin_golden_set))
        .route("/yieyu/v1/admin/fill", get(admin_fill_page))
        .layer(middleware::from_fn(request_log))
        .with_state(app);
    let addr = std::env::var("LISTEN_ADDR").unwrap_or_else(|_| "127.0.0.1:18081".into());
    let listener = tokio::net::TcpListener::bind(&addr).await.expect("bind");
    eprintln!(
        "yieyu-resolve-rust-pilot listening {addr} ts={}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    );
    axum::serve(listener, router).await.expect("serve");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain(qual: &'static str, trial: bool) -> Chain {
        Chain {
            url: "https://example.invalid/a".into(),
            qual,
            trial,
            expi: 0,
            size: 10_000_000,
        }
    }

    #[test]
    fn golden_cdk_file_roundtrip() {
        let path = std::env::temp_dir().join("yieyu_cdk_test.txt");
        std::env::set_var("GOLDEN_CDK_FILE", &path);
        std::env::remove_var("GOLDEN_GATEWAY_KEY");
        save_cookie_file(path.to_str().unwrap(), "test-cdk-value");
        assert_eq!(load_golden_cdk().as_deref(), Some("test-cdk-value"));
        let _ = std::fs::remove_file(&path);
        assert_eq!(load_golden_cdk(), None);
        std::env::remove_var("GOLDEN_CDK_FILE");
    }

    #[test]
    fn song_store_permanent_no_evict_and_range() {
        let entries = vec![
            ("a".to_string(), 600, 1), ("b".to_string(), 600, 2), ("c".to_string(), 600, 3),
        ];
        // 永久存：超任何旧封顶也不淘汰。
        assert!(evict_plan(entries.clone(), 1200, "c").is_empty());
        assert!(evict_plan(entries.clone(), 500, "a").is_empty());
        assert!(evict_plan(entries, 0, "a").is_empty());
        assert_eq!(parse_range("bytes=0-65535", 13_058_387), Some((0, 65535)));
        assert_eq!(parse_range("bytes=100-", 1000), Some((100, 999)));
        assert_eq!(parse_range("bytes=-50", 1000), Some((950, 999)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(SongCache::id("netease", "26598946", "320k").len(), 64);
    }

    #[test]
    fn lx_compat_mapping() {
        assert_eq!(lx_platform("wy"), Some("netease"));
        assert_eq!(lx_platform("kg"), Some("kugou"));
        assert_eq!(lx_platform("kw"), Some("kuwo"));
        assert_eq!(lx_platform("tx"), Some("qq"));
        assert_eq!(lx_platform("mg"), Some("migu"));
        assert_eq!(lx_platform("bi"), Some("bilibili"));
        assert_eq!(lx_platform("joox"), None);
        assert_eq!(lx_quality("master"), Some("studio"));
        assert_eq!(lx_quality("flac24bit"), Some("lossless"));
        assert_eq!(lx_quality("flac"), Some("lossless"));
        assert_eq!(lx_quality("320k"), Some("high"));
        assert_eq!(lx_quality("128k"), Some("standard"));
        assert_eq!(lx_quality("temp"), None);
        assert_eq!(lx_qual_name("studio"), "master");
        assert_eq!(lx_qual_name("lossless"), "flac");
        assert_eq!(lx_qual_name("high"), "320k");
        assert_eq!(lx_qual_name("standard"), "128k");
    }

    #[test]
    fn sha256_known() {
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn own_protocol_quality_words() {
        assert_eq!(own_quality("studio"), Some("master"));
        assert_eq!(own_quality("lossless"), Some("flac"));
        assert_eq!(own_quality("high"), Some("320k"));
        assert_eq!(own_quality("standard"), Some("128k"));
        assert_eq!(own_quality("master"), None);
        assert_eq!(own_quality_name("flac"), "lossless");
    }

    #[test]
    fn golden_gateway_mapping() {
        assert_eq!(golden_code("netease"), Some("wy"));
        assert_eq!(golden_code("kugou"), Some("kg"));
        assert_eq!(golden_code("qq"), Some("tx"));
        assert_eq!(golden_ikun_code("netease"), Some("wyy"));
        assert_eq!(golden_ikun_code("migu"), None);
        assert_eq!(golden_code("bilibili"), None);
        assert_eq!(golden_ladder("master"), ["master", "flac24bit", "flac", "320k", "128k"]);
        assert_eq!(golden_ladder("flac"), ["flac", "320k", "128k"]);
        assert_eq!(golden_ladder("128k"), ["128k"]);
        assert_eq!(golden_actual("flac", "hires"), "flac24bit");
        let bases = golden_bases("https://c.wwwweb.top/");
        assert_eq!(bases, ["https://c.wwwweb.top", "http://c.wwwweb.top", "https://api.wwwweb.top"]);
        let seq: Vec<&str> = (0..6).map(|i| golden_attempt_base(&bases, i)).collect();
        assert_eq!(seq, ["https://c.wwwweb.top", "https://c.wwwweb.top", "http://c.wwwweb.top",
            "https://c.wwwweb.top", "https://api.wwwweb.top", "https://c.wwwweb.top"]);
    }

    #[test]
    fn bilibili_stream_headers_referer() {
        let h = stream_headers("https://upos-sz-mirror.bilivideo.com/x.m4s");
        assert_eq!(h.get("Referer").map(|v| v.as_str()), Some("https://www.bilibili.com/"));
        assert!(stream_headers("https://m8.music.126.net/x.mp3").is_empty());
    }

    #[test]
    fn qq_qual_and_token() {
        assert_eq!(qq_actual_quality("F000", 1, None), "flac");
        assert_eq!(qq_actual_quality("M800", 8_300_000, Some(206)), "320k");
        assert_eq!(qq_actual_quality("M800", 3_300_000, Some(206)), "128k");
        assert_eq!(ptqrtoken(""), 0);
        assert_eq!(cookie_value("uin=o123; p_skey=abc", "uin").as_deref(), Some("o123"));
    }

    #[test]
    fn bilibili_qual_not_faked() {
        assert_eq!(bilibili_actual_quality(203_786), "128k");
        assert_eq!(bilibili_actual_quality(102_931), "128k");
        assert_eq!(bilibili_actual_quality(320_000), "320k");
    }

    #[test]
    fn migu_tone_and_url() {
        assert_eq!(migu_tone("master"), "SQ");
        assert_eq!(migu_tone("320k"), "HQ");
        assert_eq!(migu_tone("128k"), "PQ");
        let v = serde_json::json!({"a":{"playUrl":"https://x.invalid/a.mp3"}});
        assert_eq!(find_audio_url(&v), "https://x.invalid/a.mp3");
        assert_eq!(migu_actual_quality("https://x/a.flac", 1, None, "master"), "flac");
    }

    #[test]
    fn ladder_order() {
        assert_eq!(ladder("master"), ["master", "flac", "320k", "128k"]);
        assert_eq!(ladder("flac"), ["flac", "320k", "128k"]);
        assert_eq!(ladder("128k"), ["128k"]);
        assert!(ladder("bogus").is_empty());
    }

    #[test]
    fn qual_not_faked() {
        assert_eq!(actual_quality("jymaster", 0, "flac", "master"), "master");
        assert_eq!(actual_quality("lossless", 0, "flac", "master"), "flac");
        assert_eq!(actual_quality("", 128_000, "mp3", "320k"), "128k");
        assert_eq!(actual_quality("", 320_000, "mp3", "master"), "320k");
    }

    #[tokio::test]
    async fn temp_only_fallback() {
        // 高档只有 temp、低档完整：交完整，不交 temp。
        let got = run_ladder("master", |q| async move {
            match q {
                "master" => Some(chain("master", true)),
                "320k" => Some(chain("320k", false)),
                _ => None,
            }
        })
        .await
        .unwrap();
        assert_eq!(got.qual, "320k");
        assert!(!got.trial);
        // 全档只有 temp：才交 temp。
        let got = run_ladder("master", |q| async move {
            (q == "flac").then(|| chain("flac", true))
        })
        .await
        .unwrap();
        assert!(got.trial);
    }

    #[tokio::test]
    async fn first_complete_stops() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let got = run_ladder("master", |q| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { Some(chain(q, false)) }
        })
        .await
        .unwrap();
        assert_eq!(got.qual, "master");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn cooldown_and_probe() {
        let mut p = ProbeCache::default();
        p.mark_fail("1", "master");
        assert!(p.cooling("1", "master"));
        assert!(!p.cooling("1", "flac"));
        p.mark_best("1", "320k");
        assert!(p.skip_above_best("1", "master"));
        assert!(p.skip_above_best("1", "flac"));
        assert!(!p.skip_above_best("1", "320k"));
    }

    #[test]
    fn kuwo_qual_not_faked() {
        // 实测：320k 请求回 3,304,978 字节/206 秒 = 128k，报 standard 不冒充。
        assert_eq!(kuwo_actual_quality("https://x/a.mp3", 3_304_978, Some(206), "320k"), "128k");
        assert_eq!(kuwo_actual_quality("https://x/a.mp3", 8_300_000, Some(206), "320k"), "320k");
        assert_eq!(kuwo_actual_quality("https://x/a.flac", 30_000_000, Some(206), "master"), "flac");
    }

    #[test]
    fn kugou_qual_not_faked() {
        assert_eq!(kugou_actual_quality("https://x/a.mp3", 128, 4_222_435, Some(263)), "128k");
        assert_eq!(kugou_actual_quality("https://x/a.mp3", 320, 10_555_771, Some(263)), "320k");
        assert_eq!(kugou_actual_quality("https://x/a.mp3", 0, 4_222_435, Some(263)), "128k");
        assert_eq!(kugou_actual_quality("https://x/a.flac", 0, 29_406_052, Some(263)), "flac");
    }

    #[test]
    fn cross_match_strict() {
        assert!(same_song("山丘", "李宗盛", Some(438), "山丘", "李宗盛", Some(438)));
        assert!(!same_song("山丘", "李宗盛", Some(438), "山丘", "李宗盛", Some(224)));
        assert!(!same_song("我不难过", "孙燕姿", Some(272), "我不难过 (cover: 孙燕姿)", "刘慧", Some(330)));
        assert!(!same_song("山丘", "李宗盛", Some(406), "山丘 (Live)", "李宗盛", Some(405)));
        assert!(!same_song("山丘", "李宗盛", Some(406), "山丘 (DJ)", "李宗盛", Some(405)));
        assert!(!same_song("山丘", "李宗盛", Some(406), "山丘DJ舞曲串烧", "李宗盛", Some(405)));
        assert!(!same_song("山丘", "李宗盛", Some(406), "山丘", "DJ小明", Some(405)));
        assert!(!same_song("成都", "赵雷", Some(328), "成都 (夜店慢摇版)", "赵雷", Some(327)));
        assert!(same_song("山丘", "李宗盛", None, "山丘", "李宗盛", Some(224)));
        assert_eq!(extract_fields("{'NAME':'山丘'},{'NAME':'成都'}", "'NAME':'"), vec!["山丘", "成都"]);
        assert_eq!(classify(&["master:fee=1 url=null".into()]), "paid_rights");
        assert_eq!(classify(&["qq M500:purl=null cookie=false".into()]), "qq_anonymous");
    }

    #[test]
    fn qr_cookie_merge_body_music_u() {
        // 803 响应体形态：属性段跳过、双分号、响应体覆盖头里同名。
        let headers = vec!["NMTID=old; Path=/; HttpOnly".to_string(),
            "__csrf=headcsrf; Path=/".to_string()];
        let body = "MUSIC_U=abc123; Max-Age=1296000; Expires=Wed, 01-Jan-2030 00:00:00 GMT; Path=/;;__csrf=bodycsrf; Max-Age=1296000; Path=/;;NMTID=new;;";
        let merged = merge_cookie_pairs(&headers, Some(body));
        assert_eq!(cookie_value(&merged, "MUSIC_U").as_deref(), Some("abc123"));
        assert_eq!(cookie_value(&merged, "__csrf").as_deref(), Some("bodycsrf"));
        assert_eq!(cookie_value(&merged, "NMTID").as_deref(), Some("new"));
        assert!(!merged.contains("Max-Age") && !merged.contains("Path="));
        assert!(has_music_u(Some(&merged)));
        assert_eq!(csrf_of(Some(&merged)), "bodycsrf");
    }

    #[test]
    fn residual_cookie_not_authorized() {
        assert!(!has_music_u(Some("NMTID=x; __csrf=y")));
        assert!(!has_music_u(Some("MUSIC_U=; __csrf=y")));
        assert!(!has_music_u(None));
        assert_eq!(csrf_of(Some("NMTID=x")), "");
    }

    #[test]
    fn complete_cookie_wins_load_order() {
        // 环境残缺、文件完整：文件赢；反过来环境完整也赢；全残缺退回第一个。
        let (src, c) = pick_complete_cookie([
            ("env", Some("NMTID=x; __csrf=y".to_string())),
            ("wy_file", Some("MUSIC_U=abc; __csrf=z".to_string())),
            ("platform", None),
        ]);
        assert_eq!(src, "wy_file");
        assert!(has_music_u(c.as_deref()));
        let (src, _) = pick_complete_cookie([
            ("env", Some("MUSIC_U=abc".to_string())),
            ("wy_file", Some("NMTID=x".to_string())),
        ]);
        assert_eq!(src, "env");
        let (src, c) = pick_complete_cookie([
            ("env", Some("NMTID=x".to_string())),
            ("wy_file", Some("NMTID=y".to_string())),
        ]);
        assert_eq!(src, "env");
        assert_eq!(c.as_deref(), Some("NMTID=x"));
        assert_eq!(cookie_keys(Some("MUSIC_U=abc; __csrf=z")), vec!["MUSIC_U", "__csrf"]);
        assert!(cookie_keys(None).is_empty());
        assert_eq!(url_encode_component("a b+c"), "a%20b%2Bc");
        assert_eq!(merge_cookie_pairs(&[], None), "");
    }

    #[test]
    fn qr_page_embedded_no_cdn() {
        assert!(!QR_PAGE.contains("jsdelivr"));
        assert!(!QR_PAGE.contains("cdn."));
        assert!(QR_PAGE.contains("var QRCode"));
        assert!(QR_PAGE.contains("拿码失败"));
    }

    #[test]
    fn guest_cap_and_signed_cache_link() {
        // 客人封顶 high，主人全音质。
        assert_eq!(guest_capped_quality("guest", "studio"), "high");
        assert_eq!(guest_capped_quality("guest", "lossless"), "high");
        assert_eq!(guest_capped_quality("guest", "high"), "high");
        assert_eq!(guest_capped_quality("guest", "standard"), "standard");
        assert_eq!(guest_capped_quality("owner", "studio"), "studio");
        // 签名短链：对的过，改一个字符403口径，过期403口径，换钥匙id也不过。
        let id = SongCache::id("netease", "26598946", "320k");
        let sig = cache_sig("s3cret", &id, "kid123", 2000);
        assert!(cache_sig_ok("s3cret", &id, "kid123", 2000, &sig, 1000));
        let mut bad = sig.clone();
        bad.replace_range(0..1, if &sig[0..1] == "a" { "b" } else { "a" });
        assert!(!cache_sig_ok("s3cret", &id, "kid123", 2000, &bad, 1000));
        assert!(!cache_sig_ok("s3cret", &id, "kid123", 2000, &sig, 2000));
        assert!(!cache_sig_ok("s3cret", &id, "other", 2000, &sig, 1000));
        assert!(!cache_sig_ok("wrong", &id, "kid123", 2000, &sig, 1000));
    }

    #[test]
    fn prefilled_script_per_key() {
        let guest = prefilled_script("小明", "yieyu_abc123", "http://47.93.170.110:18083", "guest");
        assert!(guest.contains("const KEY = 'yieyu_abc123'"));
        assert!(guest.contains("http://47.93.170.110:18083/yieyu/v1/resolve"));
        assert!(guest.contains("QUALITYS = ['128k', '320k']"));
        assert!(!guest.contains("flac24bit']"));
        let owner = prefilled_script("夜雨", "yieyu_xyz", "http://127.0.0.1:1102", "owner");
        assert!(owner.contains("'flac', 'flac24bit'"));
        // 旧 keys.json 无 role/daily_limit 字段也能读，默认客人600。
        let old: ApiKey = serde_json::from_str(
            r#"{"id":"a1","name":"旧","hash":"h","rate_per_minute":30,"expires_at":9999999999,"created_at":1,"revoked":false,"used_today":0,"used_day":1}"#).unwrap();
        assert_eq!(old.role, "guest");
        assert_eq!(old.daily_limit, 600);
    }

    #[test]
    fn complete_rejects_trial_and_short() {
        assert!(!complete(&chain("flac", true), Some(328)));
        let mut short = chain("128k", false);
        short.size = 100_000;
        assert!(!complete(&short, Some(328)));
        assert!(complete(&chain("320k", false), Some(328)));
    }
}
