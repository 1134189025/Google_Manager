#![allow(dead_code)]

pub mod client;
pub mod cookies;
pub mod session;
pub mod wiz;

// Phase 1C 预留子模块：
// pub mod appeal;
// pub mod colab;
// pub mod flow;
// pub mod membership;

use std::fmt;

/// 默认桌面端 Firefox User-Agent（与协议参考实现保持一致）
pub const DEFAULT_DESKTOP_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:135.0) Gecko/20100101 Firefox/135.0";

/// Google 协议直连统一错误类型
#[derive(Debug, Clone)]
pub enum ProtocolError {
    /// 未提供或未找到有效的 Google Cookie
    NoCookies(String),
    /// 会话未登录或已失效
    Unauthenticated(String),
    /// Google 要求重新验证身份（RAPT / challenge）
    ReauthRequired(String),
    /// 当前会话登录的账号与目标账号不一致
    AccountMismatch(String),
    /// 触发 Google 限流（HTTP 429 等）
    RateLimited(String),
    /// 网络层、代理层或 HTTP 状态异常
    Network(String),
    /// 响应体解析或结构异常
    Parse(String),
}

impl ProtocolError {
    /// 是否属于登录态相关错误（缺少 Cookie / 未登录 / 需重验 / 账号不匹配）
    pub fn is_login_error(&self) -> bool {
        matches!(
            self,
            ProtocolError::NoCookies(_)
                | ProtocolError::Unauthenticated(_)
                | ProtocolError::ReauthRequired(_)
                | ProtocolError::AccountMismatch(_)
        )
    }

    /// 机器可读错误码
    pub fn code(&self) -> &'static str {
        match self {
            ProtocolError::NoCookies(_) => "NO_COOKIES",
            ProtocolError::Unauthenticated(_) => "UNAUTHENTICATED",
            ProtocolError::ReauthRequired(_) => "REAUTH_REQUIRED",
            ProtocolError::AccountMismatch(_) => "ACCOUNT_MISMATCH",
            ProtocolError::RateLimited(_) => "RATE_LIMITED",
            ProtocolError::Network(_) => "NETWORK",
            ProtocolError::Parse(_) => "PARSE",
        }
    }

    /// 返回适合展示给用户的简体中文提示文案
    pub fn to_user_message(&self) -> String {
        match self {
            ProtocolError::NoCookies(msg) => {
                if msg.trim().is_empty() {
                    "缺少有效的 Google 登录 Cookie，请先导入 Cookie 或打开独立浏览器登录一次"
                        .to_string()
                } else {
                    msg.clone()
                }
            }
            ProtocolError::Unauthenticated(msg) => {
                if msg.trim().is_empty() {
                    "Google 网页登录态已失效或未登录，请重新登录或更新 Cookie".to_string()
                } else {
                    msg.clone()
                }
            }
            ProtocolError::ReauthRequired(msg) => {
                if msg.trim().is_empty() {
                    "Google 要求重新验证身份（RAPT），请打开独立浏览器完成验证后重试".to_string()
                } else {
                    msg.clone()
                }
            }
            ProtocolError::AccountMismatch(msg) => {
                if msg.trim().is_empty() {
                    "当前 Cookie 对应的 Google 账号与目标账号不一致".to_string()
                } else {
                    msg.clone()
                }
            }
            ProtocolError::RateLimited(msg) => {
                if msg.trim().is_empty() {
                    "请求过于频繁，已触发 Google 限流，请稍后再试".to_string()
                } else {
                    msg.clone()
                }
            }
            ProtocolError::Network(msg) => {
                if msg.trim().is_empty() {
                    "连接 Google 服务失败，请检查网络或代理配置".to_string()
                } else {
                    msg.clone()
                }
            }
            ProtocolError::Parse(msg) => {
                if msg.trim().is_empty() {
                    "解析 Google 服务响应失败".to_string()
                } else {
                    msg.clone()
                }
            }
        }
    }
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_user_message())
    }
}

impl std::error::Error for ProtocolError {}

/// 协议客户端运行参数配置
#[derive(Debug, Clone)]
pub struct ProtocolRuntimeConfig {
    /// 可选代理地址（支持 http / https / socks5 / socks5h）
    pub proxy_url: Option<String>,
    /// 单次请求超时时间（秒），默认 20，有效范围 5..=60
    pub timeout_secs: u64,
    /// 可选自定义 User-Agent，为空时回退至 `DEFAULT_DESKTOP_UA`
    pub user_agent: Option<String>,
}

impl Default for ProtocolRuntimeConfig {
    fn default() -> Self {
        Self {
            proxy_url: None,
            timeout_secs: 20,
            user_agent: None,
        }
    }
}

impl ProtocolRuntimeConfig {
    /// 获取限幅到 5..=60 秒后的超时时间
    pub fn effective_timeout_secs(&self) -> u64 {
        self.timeout_secs.clamp(5, 60)
    }

    /// 获取生效的 User-Agent
    pub fn effective_user_agent(&self) -> &str {
        self.user_agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_DESKTOP_UA)
    }
}
