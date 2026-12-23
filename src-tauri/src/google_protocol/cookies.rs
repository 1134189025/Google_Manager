use chrono::{DateTime, NaiveDateTime, Utc};
use reqwest::cookie::CookieStore;
use reqwest::header::HeaderValue;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::RwLock;
use url::Url;
use uuid::Uuid;

/// 单个文件共享读取上限（64 MiB，与参考实现一致）
const MAX_COOKIE_DB_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Google 登录态关键认证 Cookie 名称集合
const GOOGLE_AUTH_COOKIE_NAMES: &[&str] = &[
    "SID",
    "HSID",
    "SSID",
    "SAPISID",
    "__Secure-1PSID",
    "__Secure-3PSID",
    "__Secure-1PAPISID",
    "__Secure-3PAPISID",
];

/// 单条标准化的 Google Cookie
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoogleCookie {
    pub name: String,
    pub value: String,
    /// 标准化域名：小写、保留可选前导 `.`
    pub domain: String,
    /// 路径，默认 `"/"`
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    /// Unix 秒级过期时间戳；`None` 或 `<= 0` 表示会话 Cookie
    pub expires: Option<i64>,
}

impl From<crate::cdp::ExtractedCdpCookie> for GoogleCookie {
    fn from(c: crate::cdp::ExtractedCdpCookie) -> Self {
        Self {
            name: c.name,
            value: c.value,
            domain: c.domain,
            path: c.path,
            secure: c.secure,
            http_only: c.http_only,
            expires: c.expires,
        }
    }
}

/// 将 CDP 抽取的 Cookie 列表转换为经清洗去重的 `GoogleCookie` 列表
pub fn from_cdp_cookies(cookies: Vec<crate::cdp::ExtractedCdpCookie>) -> Vec<GoogleCookie> {
    sanitize_and_dedupe_cookies(cookies.into_iter().map(GoogleCookie::from).collect())
}

/// 标准化域名：去除首尾空白、转小写、去除至多一个标准 FQDN 尾点，保留可选前导 `.`
fn normalize_domain(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    let trimmed = trimmed.strip_suffix('.').unwrap_or(&trimmed);
    trimmed.to_string()
}

/// 标准化路径：空或非 `/` 开头时回退为 `"/"`
fn normalize_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.starts_with('/') {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 判断字符串是否包含控制字符（含 CR/LF/NUL）
fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// 校验 Cookie 名称是否合法（不含控制字符、空白、分号、等号）
fn is_valid_cookie_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    name.bytes()
        .all(|b| b > 0x20 && b < 0x7f && b != b';' && b != b'=' && b != b',')
}

/// 校验 Cookie 值是否可安全写入请求头（仅允许可见 ASCII 且不含分号与控制字符）
fn is_valid_cookie_value(value: &str) -> bool {
    value
        .bytes()
        .all(|b| (0x20..=0x7E).contains(&b) && b != b';')
}

/// 校验单个 DNS 标签是否合法（非空、1..=63 字节、仅含 ASCII 字母/数字/`-`、首尾不能是 `-`）
fn is_valid_dns_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return false;
    }
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

/// 精确判断域名是否归属 Google（仅匹配 `google.com`、`.google.com` 或 `*.google.com`，防止非法主机名与 `evilgoogle.com` 绕过）
pub fn is_google_domain(domain: &str) -> bool {
    let trimmed = domain.trim();
    if trimmed.is_empty() || has_control_chars(trimmed) {
        return false;
    }
    // 拒绝前导多个点（如 "..google.com"）或纯点号
    if trimmed.starts_with("..") {
        return false;
    }
    // 仅允许标准 FQDN 单个尾点，拒绝 "google.com.." 等非法形式
    let without_trailing_dot = trimmed.strip_suffix('.').unwrap_or(trimmed);
    if without_trailing_dot.is_empty() {
        return false;
    }
    // 允许至多一个前导点（Cookie 通配域形式 `.google.com` / `.accounts.google.com`）
    let bare = without_trailing_dot
        .strip_prefix('.')
        .unwrap_or(without_trailing_dot)
        .to_ascii_lowercase();
    if bare.is_empty() || bare.starts_with('.') {
        return false;
    }
    // 严格校验每个 DNS 标签
    if !bare.split('.').all(is_valid_dns_label) {
        return false;
    }
    bare == "google.com" || bare.ends_with(".google.com")
}

/// 判断 Cookie 在给定 Unix 秒级时间戳下是否已过期；`None` 或 `<= 0` 视为会话 Cookie（未过期）
pub fn is_cookie_expired(c: &GoogleCookie, now_unix: i64) -> bool {
    match c.expires {
        Some(ts) if ts > 0 => ts <= now_unix,
        _ => false,
    }
}

/// 检查 Cookie 集合中是否存在至少一个未过期且值非空的 Google 关键登录 Cookie
pub fn has_valid_google_auth_cookies(cookies: &[GoogleCookie]) -> bool {
    let now = Utc::now().timestamp();
    cookies.iter().any(|c| {
        !c.value.trim().is_empty()
            && is_google_domain(&c.domain)
            && !is_cookie_expired(c, now)
            && GOOGLE_AUTH_COOKIE_NAMES.contains(&c.name.as_str())
    })
}

/// 清洗并去重 Google Cookie：
/// - 丢弃空名、含非法控制字符/CRLF 的项
/// - 仅保留 `is_google_domain` 归属项
/// - 丢弃已过期项
/// - 按 `(name, domain, path)` 去重，后写入覆盖先写入
pub fn sanitize_and_dedupe_cookies(cookies: Vec<GoogleCookie>) -> Vec<GoogleCookie> {
    let now = Utc::now().timestamp();
    let mut order: Vec<(String, String, String)> = Vec::new();
    let mut map: HashMap<(String, String, String), GoogleCookie> = HashMap::new();

    for mut c in cookies {
        c.name = c.name.trim().to_string();
        c.value = c.value.trim().to_string();
        c.domain = normalize_domain(&c.domain);
        c.path = normalize_path(&c.path);
        if c.expires.is_some_and(|ts| ts <= 0) {
            c.expires = None;
        }

        if !is_valid_cookie_name(&c.name) || !is_valid_cookie_value(&c.value) {
            continue;
        }
        if has_control_chars(&c.domain) || has_control_chars(&c.path) {
            continue;
        }
        if !is_google_domain(&c.domain) {
            continue;
        }
        if is_cookie_expired(&c, now) {
            continue;
        }

        let key = (c.name.clone(), c.domain.clone(), c.path.clone());
        if !map.contains_key(&key) {
            order.push(key.clone());
        }
        map.insert(key, c);
    }

    order.into_iter().filter_map(|k| map.remove(&k)).collect()
}

/// 解析时间戳数值（兼容毫秒/秒浮点，如 Chrome/Cookie-Editor 导出的 `expirationDate`）
fn normalize_expiry_f64(raw: f64) -> Option<i64> {
    if !raw.is_finite() || raw <= 0.0 {
        return None;
    }
    // 超过 1e12 视为毫秒时间戳，转换为秒
    let secs = if raw > 1_000_000_000_000.0 {
        (raw / 1000.0).floor()
    } else {
        raw.floor()
    };
    if secs <= 0.0 {
        None
    } else {
        Some(secs as i64)
    }
}

fn parse_expiry_value(val: &Value) -> Option<i64> {
    if let Some(n) = val.as_f64() {
        return normalize_expiry_f64(n);
    }
    if let Some(n) = val.as_i64() {
        return normalize_expiry_f64(n as f64);
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(n) = trimmed.parse::<f64>() {
            return normalize_expiry_f64(n);
        }
        return parse_http_date_to_unix(trimmed);
    }
    None
}

fn parse_json_cookies(raw: &str) -> Result<Vec<GoogleCookie>, String> {
    let parsed: Value = serde_json::from_str(raw).map_err(|e| format!("JSON Cookie 解析失败: {e}"))?;
    let items = match parsed {
        Value::Array(arr) => arr,
        Value::Object(mut obj) => {
            if let Some(Value::Array(arr)) = obj.remove("cookies") {
                arr
            } else {
                return Err("JSON Cookie 根节点必须是数组（或包含 cookies 数组字段）".to_string());
            }
        }
        _ => return Err("JSON Cookie 格式无效，期望数组".to_string()),
    };

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let value = obj
            .get("value")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }
        let domain = obj
            .get("domain")
            .or_else(|| obj.get("host"))
            .and_then(|v| v.as_str())
            .map(normalize_domain)
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| ".google.com".to_string());
        let path = obj
            .get("path")
            .and_then(|v| v.as_str())
            .map(normalize_path)
            .unwrap_or_else(|| "/".to_string());
        let secure = obj
            .get("secure")
            .or_else(|| obj.get("isSecure"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let http_only = obj
            .get("httpOnly")
            .or_else(|| obj.get("http_only"))
            .or_else(|| obj.get("isHttpOnly"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let expires = obj
            .get("expirationDate")
            .or_else(|| obj.get("expires"))
            .or_else(|| obj.get("expiry"))
            .and_then(parse_expiry_value);

        out.push(GoogleCookie {
            name,
            value,
            domain,
            path,
            secure,
            http_only,
            expires,
        });
    }
    Ok(out)
}

fn looks_like_netscape_cookies(raw: &str) -> bool {
    let mut tab_rows = 0usize;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("# Netscape HTTP Cookie File")
            || trimmed.starts_with("# HTTP Cookie File")
        {
            return true;
        }
        let effective = trimmed.strip_prefix("#HttpOnly_").unwrap_or(trimmed);
        if effective.starts_with('#') {
            continue;
        }
        if effective.split('\t').count() >= 7 {
            tab_rows += 1;
            if tab_rows >= 1 {
                return true;
            }
        }
    }
    false
}

fn parse_netscape_cookies(raw: &str) -> Result<Vec<GoogleCookie>, String> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        let trimmed_start = trimmed.trim_start();
        if trimmed_start.is_empty() {
            continue;
        }
        let (http_only, body) = if let Some(rest) = trimmed_start.strip_prefix("#HttpOnly_") {
            (true, rest)
        } else if trimmed_start.starts_with('#') {
            continue;
        } else {
            (false, trimmed_start)
        };

        let cols: Vec<&str> = body.split('\t').collect();
        if cols.len() < 7 {
            continue;
        }
        let domain = normalize_domain(cols[0]);
        let include_subdomains = cols[1].trim().eq_ignore_ascii_case("true");
        let domain = if include_subdomains && !domain.starts_with('.') && !domain.is_empty() {
            format!(".{domain}")
        } else {
            domain
        };
        let path = normalize_path(cols[2]);
        let secure = cols[3].trim().eq_ignore_ascii_case("true");
        let expires = cols[4]
            .trim()
            .parse::<f64>()
            .ok()
            .and_then(normalize_expiry_f64);
        let name = cols[5].trim().to_string();
        // 兼容值中罕见包含 tab 的情况：把第 7 列及之后拼回
        let value = cols[6..].join("\t");
        if name.is_empty() {
            continue;
        }

        out.push(GoogleCookie {
            name,
            value,
            domain,
            path,
            secure,
            http_only,
            expires,
        });
    }
    Ok(out)
}

fn strip_cookie_header_prefixes(raw: &str) -> &str {
    let mut s = raw.trim();
    while s.len() >= 7 && s.as_bytes()[..7].eq_ignore_ascii_case(b"cookie:") {
        s = s[7..].trim_start();
    }
    s
}

fn parse_raw_cookie_header(raw: &str) -> Vec<GoogleCookie> {
    let s = strip_cookie_header_prefixes(raw);

    let mut out = Vec::new();
    for seg in s.split(|c| c == ';' || c == '\r' || c == '\n') {
        let seg = strip_cookie_header_prefixes(seg);
        if seg.is_empty() {
            continue;
        }
        let Some(eq) = seg.find('=') else {
            continue;
        };
        let name = seg[..eq].trim();
        let value = seg[eq + 1..].trim();
        if name.is_empty() {
            continue;
        }
        out.push(GoogleCookie {
            name: name.to_string(),
            value: value.to_string(),
            domain: ".google.com".to_string(),
            path: "/".to_string(),
            secure: true,
            http_only: false,
            expires: None,
        });
    }
    out
}

/// 自动识别并解析手动粘贴的三种 Cookie 格式：
/// 1. JSON 数组（兼容 Chrome / Cookie-Editor / EditThisCookie 导出）
/// 2. Netscape `cookies.txt`（7 列 tab 分隔，支持 `#HttpOnly_` 前缀）
/// 3. 原始 `Cookie:` 请求头字符串
pub fn parse_manual_cookies_auto(raw: &str) -> Result<Vec<GoogleCookie>, String> {
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err("Cookie 内容为空".to_string());
    }

    let parsed = if trimmed.starts_with('[') || trimmed.starts_with('{') {
        parse_json_cookies(trimmed)?
    } else if looks_like_netscape_cookies(trimmed) {
        parse_netscape_cookies(trimmed)?
    } else {
        parse_raw_cookie_header(trimmed)
    };

    let cleaned = sanitize_and_dedupe_cookies(parsed);
    if cleaned.is_empty() {
        return Err(
            "未解析到任何有效的未过期 Google Cookie（支持 JSON 数组、Netscape cookies.txt 或 Cookie 请求头）"
                .to_string(),
        );
    }
    Ok(cleaned)
}

/// 临时目录 RAII 守卫，Drop 时自动清理拷贝出来的 SQLite 副本
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).map_err(|e| format!("创建临时 Cookie 读取目录失败: {e}"))?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Windows 共享只读读取文件（允许 Firefox/Camoufox 运行中锁定 cookies.sqlite / -wal / -shm）
#[cfg(windows)]
fn read_file_shared_limited(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING,
    };

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let err = std::io::Error::last_os_error();
        return Err(format!("无法以共享只读方式打开 {}: {err}", path.display()));
    }

    // 所有权交由 File 管理，函数返回时自动 CloseHandle
    let file = unsafe { fs::File::from_raw_handle(handle as std::os::windows::io::RawHandle) };
    let mut buf = Vec::new();
    file.take(max_bytes)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取 {} 失败: {e}", path.display()))?;
    Ok(buf)
}

#[cfg(not(windows))]
fn read_file_shared_limited(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    let file = fs::File::open(path).map_err(|e| format!("无法打开 {}: {e}", path.display()))?;
    let mut buf = Vec::new();
    file.take(max_bytes)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取 {} 失败: {e}", path.display()))?;
    Ok(buf)
}

/// 从 Firefox / Camoufox 配置目录（或直接传入的 `cookies.sqlite` 路径）读取 Google Cookie。
///
/// Windows 下通过 `CreateFileW` 以 `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`
/// 共享只读拷贝主库及 `-wal` / `-shm` 到临时目录，再以 `rusqlite` 只读模式查询 `moz_cookies`。
pub fn read_firefox_profile_cookies(profile_dir: &Path) -> Result<Vec<GoogleCookie>, String> {
    let db_src = if profile_dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("cookies.sqlite"))
        || profile_dir.is_file()
    {
        profile_dir.to_path_buf()
    } else {
        profile_dir.join("cookies.sqlite")
    };

    if !db_src.exists() {
        return Err(format!("未找到 Firefox Cookie 数据库: {}", db_src.display()));
    }

    let tmp_guard = TempDirGuard::new("gm-ff-cookies")?;
    let db_dst = tmp_guard.path().join("cookies.sqlite");
    let main_bytes = read_file_shared_limited(&db_src, MAX_COOKIE_DB_FILE_BYTES)?;
    fs::write(&db_dst, &main_bytes).map_err(|e| format!("写入临时 cookies.sqlite 失败: {e}"))?;

    // 尽量同步拷贝 -wal 和 -shm（浏览器正在运行且尚未 checkpoint 时包含最新登录态）
    for suffix in ["-wal", "-shm"] {
        let mut src_os = db_src.as_os_str().to_os_string();
        src_os.push(suffix);
        let sidecar_src = PathBuf::from(src_os);
        if sidecar_src.exists() {
            if let Ok(bytes) = read_file_shared_limited(&sidecar_src, MAX_COOKIE_DB_FILE_BYTES) {
                let mut dst_os = db_dst.as_os_str().to_os_string();
                dst_os.push(suffix);
                let _ = fs::write(PathBuf::from(dst_os), &bytes);
            }
        }
    }

    let conn = Connection::open_with_flags(&db_dst, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("只读打开 cookies.sqlite 失败: {e}"))?;

    // 检查表结构以兼容缺少 isHttpOnly 列的老版本 Firefox 数据库
    let has_http_only = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(moz_cookies)")
            .map_err(|e| format!("查询 moz_cookies 表结构失败: {e}"))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| format!("读取 moz_cookies 列信息失败: {e}"))?;
        let mut found_table = false;
        let mut found_http_only = false;
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("遍历 moz_cookies 列信息失败: {e}"))?
        {
            found_table = true;
            let col_name: String = row.get(1).unwrap_or_default();
            if col_name.eq_ignore_ascii_case("isHttpOnly") {
                found_http_only = true;
            }
        }
        if !found_table {
            return Err("cookies.sqlite 中未找到 moz_cookies 表".to_string());
        }
        found_http_only
    };

    let sql = if has_http_only {
        "SELECT name, value, host, path, isSecure, isHttpOnly, expiry FROM moz_cookies"
    } else {
        "SELECT name, value, host, path, isSecure, 0 AS isHttpOnly, expiry FROM moz_cookies"
    };

    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| format!("准备 moz_cookies 查询语句失败: {e}"))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| format!("查询 moz_cookies 失败: {e}"))?;

    let mut raw_cookies = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|e| format!("读取 moz_cookies 记录失败: {e}"))?
    {
        let name: String = row.get(0).unwrap_or_default();
        let value: String = row.get(1).unwrap_or_default();
        let host: String = row.get(2).unwrap_or_default();
        let path: String = row.get::<_, Option<String>>(3).unwrap_or(None).unwrap_or_default();
        let is_secure: i64 = row.get::<_, Option<i64>>(4).unwrap_or(None).unwrap_or(0);
        let is_http_only: i64 = row.get::<_, Option<i64>>(5).unwrap_or(None).unwrap_or(0);
        let expiry_raw: Option<i64> = row.get::<_, Option<i64>>(6).unwrap_or(None);

        let domain = normalize_domain(&host);
        if !is_google_domain(&domain) {
            continue;
        }

        // Firefox 新版 moz_cookies.expiry 为秒，部分版本或扩展可能写入毫秒，做统一归一
        let expires = expiry_raw.and_then(|ts| {
            if ts <= 0 {
                None
            } else if ts > 1_000_000_000_000 {
                Some(ts / 1000)
            } else {
                Some(ts)
            }
        });

        raw_cookies.push(GoogleCookie {
            name,
            value,
            domain,
            path: normalize_path(&path),
            secure: is_secure != 0,
            http_only: is_http_only != 0,
            expires,
        });
    }

    Ok(sanitize_and_dedupe_cookies(raw_cookies))
}

/// 解析月份缩写（忽略大小写）为 1..=12
fn parse_month_abbr(m: &str) -> Option<u32> {
    match m.to_ascii_lowercase().as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

/// 解析两位年份 RFC 850 / 简化 HTTP 日期（如 `Sunday, 06-Nov-37 08:49:37 GMT` / `Sun, 06-Nov-37 08:49:37 UTC`）
/// 按 RFC 6265 两位年份映射规则：`00..=69` → `2000..=2069`，`70..=99` → `1970..=1999`
fn parse_rfc850_two_digit_year_date(raw: &str) -> Option<i64> {
    let s = raw.trim();
    // 去掉可选星期前缀（如 `Sunday,` / `Sun,`）
    let body = match s.find(',') {
        Some(idx) => s[idx + 1..].trim(),
        None => s,
    };
    let mut tokens = body.split_whitespace();
    let date_tok = tokens.next()?;
    let time_tok = tokens.next()?;
    let tz_tok = tokens.next()?;
    if tokens.next().is_some() {
        return None;
    }
    if !tz_tok.eq_ignore_ascii_case("GMT") && !tz_tok.eq_ignore_ascii_case("UTC") {
        return None;
    }

    // 日期段支持 `dd-Mon-yy` 或 `dd Mon yy`（此处先处理 `dd-Mon-yy`）
    let date_parts: Vec<&str> = date_tok.split('-').collect();
    if date_parts.len() != 3 {
        return None;
    }
    if date_parts[2].len() != 2 || !date_parts[2].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let day: u32 = date_parts[0].parse().ok()?;
    let month = parse_month_abbr(date_parts[1])?;
    let yy: i32 = date_parts[2].parse().ok()?;
    let year = if yy <= 69 { 2000 + yy } else { 1900 + yy };

    let time_parts: Vec<&str> = time_tok.split(':').collect();
    if time_parts.len() != 3 {
        return None;
    }
    let hour: u32 = time_parts[0].parse().ok()?;
    let min: u32 = time_parts[1].parse().ok()?;
    let sec: u32 = time_parts[2].parse().ok()?;

    let date = chrono::NaiveDate::from_ymd_opt(year, month, day)?;
    let ndt = date.and_hms_opt(hour, min, sec)?;
    Some(ndt.and_utc().timestamp())
}

/// 解析 RFC 6265 / RFC 1123 / RFC 850 / asctime 风格的 HTTP `Expires` 日期为 Unix 秒级时间戳
fn parse_http_date_to_unix(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(s) {
        return Some(dt.timestamp());
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp());
    }
    // 优先处理 RFC 850 两位年份格式（避免 chrono `%y` 或星期缩写校验差异）
    if let Some(ts) = parse_rfc850_two_digit_year_date(s) {
        return Some(ts);
    }
    // 常见 Set-Cookie Expires 格式（含带连字符的 dd-Mon-yyyy / dd-Mon-yy，Google 常用此格式）
    const FORMATS: &[&str] = &[
        "%a, %d-%b-%Y %H:%M:%S GMT",
        "%a, %d %b %Y %H:%M:%S GMT",
        "%A, %d-%b-%Y %H:%M:%S GMT",
        "%a %b %e %H:%M:%S %Y",
        "%a, %d-%b-%Y %H:%M:%S UTC",
        "%a, %d %b %Y %H:%M:%S UTC",
        "%A, %d-%b-%Y %H:%M:%S UTC",
        "%a, %d-%b-%y %H:%M:%S GMT",
        "%a, %d %b %y %H:%M:%S GMT",
        "%a, %d-%b-%y %H:%M:%S UTC",
        "%a, %d %b %y %H:%M:%S UTC",
        "%A, %d-%b-%y %H:%M:%S GMT",
        "%A, %d-%b-%y %H:%M:%S UTC",
    ];
    for fmt in FORMATS {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(ndt.and_utc().timestamp());
        }
    }
    None
}

/// RFC 6265 域名匹配：
/// - `cookie_domain` 带前导 `.`（通配域）：匹配根域本身（去掉前导 `.`）及其任意子域
/// - `cookie_domain` 无前导 `.`（host-only）：仅精确匹配该 host
fn cookie_domain_matches(cookie_domain: &str, request_host: &str) -> bool {
    let host = request_host.trim().to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    if host.is_empty() {
        return false;
    }
    if let Some(bare) = cookie_domain.strip_prefix('.') {
        host == bare || host.ends_with(cookie_domain)
    } else {
        host == cookie_domain
    }
}

/// 校验 Set-Cookie 指定的 Domain 属性是否合法归属当前请求 host（防止跨站 Cookie 注入）
fn is_allowed_set_cookie_domain(cookie_domain: &str, request_host: &str) -> bool {
    let host = request_host.trim().to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    if host.is_empty() || !is_google_domain(cookie_domain) {
        return false;
    }
    let bare = cookie_domain.strip_prefix('.').unwrap_or(cookie_domain);
    host == bare || host.ends_with(&format!(".{bare}"))
}

/// RFC 6265 路径前缀匹配
fn cookie_path_matches(cookie_path: &str, request_path: &str) -> bool {
    let req_path = if request_path.is_empty() {
        "/"
    } else {
        request_path
    };
    if cookie_path == "/" {
        return true;
    }
    if req_path == cookie_path {
        return true;
    }
    if req_path.starts_with(cookie_path) {
        if cookie_path.ends_with('/') {
            return true;
        }
        return req_path.as_bytes().get(cookie_path.len()) == Some(&b'/');
    }
    false
}

/// RFC 6265 默认路径计算（Set-Cookie 未显式指定 Path 时）
fn default_cookie_path(request_path: &str) -> String {
    if request_path.is_empty() || !request_path.starts_with('/') {
        return "/".to_string();
    }
    if request_path == "/" {
        return "/".to_string();
    }
    match request_path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => request_path[..idx].to_string(),
    }
}

/// 解析单条 `Set-Cookie` 响应头，返回 `(GoogleCookie, should_delete)`
fn parse_set_cookie_header(raw: &str, url: &Url, now_unix: i64) -> Option<(GoogleCookie, bool)> {
    let req_host = url.host_str()?.trim().to_ascii_lowercase();
    if req_host.is_empty() {
        return None;
    }

    let mut parts = raw.split(';');
    let first = parts.next()?.trim();
    let eq = first.find('=')?;
    let name = first[..eq].trim();
    let value = first[eq + 1..].trim();
    if !is_valid_cookie_name(name) || !is_valid_cookie_value(value) {
        return None;
    }

    // 默认 host-only（无前导点）
    let mut domain = req_host.clone();
    let mut has_domain_attr = false;
    let mut path = default_cookie_path(url.path());
    let mut secure = false;
    let mut http_only = false;
    let mut expires: Option<i64> = None;
    let mut has_max_age = false;
    let mut should_delete = false;

    for attr in parts {
        let attr = attr.trim();
        if attr.is_empty() {
            continue;
        }
        if let Some(eq_idx) = attr.find('=') {
            let k = attr[..eq_idx].trim();
            let v = attr[eq_idx + 1..].trim();
            if k.eq_ignore_ascii_case("domain") {
                has_domain_attr = true;
                let norm = normalize_domain(v);
                if !norm.is_empty() {
                    // RFC 6265: 显式 Domain 属性按通配域处理，统一带前导 `.`
                    domain = if norm.starts_with('.') {
                        norm
                    } else {
                        format!(".{norm}")
                    };
                }
            } else if k.eq_ignore_ascii_case("path") {
                if v.starts_with('/') && !has_control_chars(v) {
                    path = v.to_string();
                }
            } else if k.eq_ignore_ascii_case("max-age") {
                if let Ok(secs) = v.parse::<i64>() {
                    has_max_age = true;
                    if secs <= 0 {
                        should_delete = true;
                        expires = Some(1);
                    } else {
                        should_delete = false;
                        expires = Some(now_unix.saturating_add(secs));
                    }
                }
            } else if k.eq_ignore_ascii_case("expires") && !has_max_age {
                if let Some(ts) = parse_http_date_to_unix(v) {
                    if ts <= now_unix {
                        should_delete = true;
                    }
                    expires = Some(ts);
                }
            }
        } else if attr.eq_ignore_ascii_case("secure") {
            secure = true;
        } else if attr.eq_ignore_ascii_case("httponly") {
            http_only = true;
        }
    }

    // RFC 6265bis Cookie 前缀约束：
    // - `__Secure-` 与 `__Host-` 必须通过 HTTPS 且带有 `Secure` 属性
    // - `__Host-` 还必须未指定 `Domain` 且 `Path=/`
    let name_lower = name.to_ascii_lowercase();
    let is_https = url.scheme().eq_ignore_ascii_case("https");
    if name_lower.starts_with("__secure-") {
        if !is_https || !secure {
            return None;
        }
    } else if name_lower.starts_with("__host-") {
        if !is_https || !secure || has_domain_attr || path != "/" {
            return None;
        }
    }

    if !is_allowed_set_cookie_domain(&domain, &req_host) {
        return None;
    }

    let cookie = GoogleCookie {
        name: name.to_string(),
        value: value.to_string(),
        domain,
        path,
        secure,
        http_only,
        expires,
    };
    Some((cookie, should_delete))
}

/// 线程安全的 Google 专属 Cookie 容器，实现了 `reqwest::cookie::CookieStore`
pub struct GoogleCookieJar {
    cookies: RwLock<Vec<GoogleCookie>>,
    dirty: AtomicBool,
}

impl GoogleCookieJar {
    pub fn new(cookies: Vec<GoogleCookie>) -> Self {
        Self {
            cookies: RwLock::new(sanitize_and_dedupe_cookies(cookies)),
            dirty: AtomicBool::new(false),
        }
    }

    /// 导出当前 Cookie 列表快照（已剔除过期项）
    pub fn snapshot(&self) -> Vec<GoogleCookie> {
        let now = Utc::now().timestamp();
        let guard = self.cookies.read().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .filter(|c| !is_cookie_expired(c, now))
            .cloned()
            .collect()
    }

    /// 是否有通过响应 `Set-Cookie` 产生的变更
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    /// 按候选名称列表顺序查找匹配指定 host 的首个非空未过期 Cookie 值（供 `SAPISIDHASH` 使用）
    pub fn get_cookie_value(&self, names: &[&str], host: &str) -> Option<String> {
        let now = Utc::now().timestamp();
        let guard = self.cookies.read().unwrap_or_else(|e| e.into_inner());
        let check_host = host.trim();

        for target_name in names {
            // 优先匹配精确/通配域命中 host 的项
            if !check_host.is_empty() {
                if let Some(c) = guard.iter().find(|c| {
                    c.name == *target_name
                        && !c.value.is_empty()
                        && !is_cookie_expired(c, now)
                        && cookie_domain_matches(&c.domain, check_host)
                }) {
                    return Some(c.value.clone());
                }
            }
            // 兜底匹配任意有效 Google 域的同名 Cookie
            if let Some(c) = guard.iter().find(|c| {
                c.name == *target_name
                    && !c.value.is_empty()
                    && !is_cookie_expired(c, now)
                    && is_google_domain(&c.domain)
            }) {
                return Some(c.value.clone());
            }
        }
        None
    }
}

impl CookieStore for GoogleCookieJar {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let now = Utc::now().timestamp();
        let mut updates: Vec<(GoogleCookie, bool)> = Vec::new();
        for header in cookie_headers {
            let Ok(raw) = header.to_str() else {
                continue;
            };
            if let Some(parsed) = parse_set_cookie_header(raw, url, now) {
                updates.push(parsed);
            }
        }
        if updates.is_empty() {
            return;
        }

        let mut guard = self.cookies.write().unwrap_or_else(|e| e.into_inner());
        let mut changed = false;
        for (cookie, should_delete) in updates {
            let existing_idx = guard.iter().position(|c| {
                c.name == cookie.name && c.domain == cookie.domain && c.path == cookie.path
            });
            if should_delete {
                if let Some(idx) = existing_idx {
                    guard.remove(idx);
                    changed = true;
                }
            } else if let Some(idx) = existing_idx {
                guard[idx] = cookie;
                changed = true;
            } else {
                guard.push(cookie);
                changed = true;
            }
        }
        if changed {
            self.dirty.store(true, Ordering::Relaxed);
        }
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        let host = url.host_str()?;
        let is_https = url.scheme().eq_ignore_ascii_case("https");
        let path = url.path();
        let now = Utc::now().timestamp();

        let guard = self.cookies.read().unwrap_or_else(|e| e.into_inner());
        let mut matched: Vec<&GoogleCookie> = guard
            .iter()
            .filter(|c| {
                !is_cookie_expired(c, now)
                    && (!c.secure || is_https)
                    && cookie_domain_matches(&c.domain, host)
                    && cookie_path_matches(&c.path, path)
                    && is_valid_cookie_name(&c.name)
                    && is_valid_cookie_value(&c.value)
            })
            .collect();

        if matched.is_empty() {
            return None;
        }

        // 按路径长度降序、host-only 优先于通配域排序（符合 RFC 6265 优先级习惯）
        matched.sort_by(|a, b| {
            b.path
                .len()
                .cmp(&a.path.len())
                .then_with(|| a.domain.starts_with('.').cmp(&b.domain.starts_with('.')))
        });

        // 避免同次请求发送重复 name 的干扰 Cookie，保留最具体的一条；
        // 纵深防御：逐条校验 HeaderValue 合法性，防止单条坏值连坐清空整批 Cookie
        let mut seen_names = std::collections::HashSet::with_capacity(matched.len());
        let mut pairs = Vec::with_capacity(matched.len());
        for c in matched {
            let pair = format!("{}={}", c.name, c.value);
            if HeaderValue::from_str(&pair).is_err() {
                continue;
            }
            if seen_names.insert(c.name.as_str()) {
                pairs.push(pair);
            }
        }

        if pairs.is_empty() {
            return None;
        }
        let joined = pairs.join("; ");
        HeaderValue::from_str(&joined).ok()
    }
}
