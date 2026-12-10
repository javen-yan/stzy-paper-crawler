use serde::Serialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("{0}")]
    Validation(String),

    #[error("{0}")]
    NotFound(String),

    #[error("{0}")]
    Conflict(String),

    #[error("STZY API error {code}: {message}")]
    StzyApi { code: String, message: String },

    #[error("STZY Auth expired {code}: {message}")]
    AuthExpired { code: String, message: String },

    #[error("任务已停止")]
    RequestStopped,

    #[error("任务已停止")]
    Cancelled,

    #[error("{0}")]
    InvalidDownloadContent(String),

    #[error("{0}")]
    ProxyUnavailable(String),

    #[error("{0}")]
    Runtime(String),

    #[error("{0}")]
    Message(String),

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Http(#[from] reqwest::Error),
}

impl AppError {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled | Self::RequestStopped)
    }

    pub fn requires_login(&self) -> bool {
        match self {
            Self::AuthExpired { .. } => true,
            Self::StzyApi { code, message } => is_auth_expired_payload(code, message),
            _ => false,
        }
    }

    pub fn is_transient_network(&self) -> bool {
        match self {
            Self::ProxyUnavailable(_) => true,
            Self::Http(err) => {
                if let Some(status) = err.status() {
                    let code = status.as_u16();
                    return matches!(code, 408 | 429 | 500 | 502 | 503 | 504);
                }
                true
            }
            Self::Runtime(msg) => {
                msg.starts_with("HTTP 429")
                    || msg.starts_with("HTTP 5")
                    || msg.contains("超时")
                    || msg.contains("timeout")
            }
            _ => false,
        }
    }

    pub fn status_code(&self) -> u16 {
        match self {
            Self::Validation(_) => 400,
            Self::NotFound(_) => 404,
            Self::Conflict(_) => 409,
            Self::AuthExpired { .. } => 401,
            Self::StzyApi { .. } if self.requires_login() => 401,
            _ => 500,
        }
    }

    pub fn user_message(&self) -> String {
        match self {
            Self::StzyApi { message, .. } | Self::AuthExpired { message, .. } => message.clone(),
            other => other.to_string(),
        }
    }
}

/// Classifies whether an API `code` / `message` indicates expired or missing authentication.
pub fn is_auth_expired_payload(code: &str, message: &str) -> bool {
    let trimmed_code = code.trim();
    if matches!(trimmed_code, "-1" | "401" | "40100" | "40101" | "10001") {
        return true;
    }
    let lower = message.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    if lower.contains("额度不足") || lower.contains("无下载权限") || lower.contains('豆') {
        return false;
    }
    if lower.contains("登录")
        || lower.contains("未授权")
        || lower.contains("认证失败")
        || lower.contains("unauthorized")
        || lower.contains("凭证失效")
        || lower.contains("凭证过期")
    {
        return true;
    }
    lower.contains("token")
        && (lower.contains("过期")
            || lower.contains("失效")
            || lower.contains("无效")
            || lower.contains("expired")
            || lower.contains("invalid")
            || lower.contains("错误"))
}

/// Classifies deterministic login failures where retrying the same credentials is futile or risky.
pub fn is_deterministic_login_failure(_code: &str, message: &str) -> bool {
    let lower = message.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    [
        "密码错误",
        "账号或密码",
        "用户名或密码",
        "手机号或密码",
        "账号不存在",
        "用户不存在",
        "已禁用",
        "被锁定",
        "冻结",
        "验证码",
        "bad credentials",
        "invalid password",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

#[derive(Debug, Serialize)]
pub struct CommandErrorPayload {
    pub detail: String,
    pub status: u16,
}

impl Serialize for AppError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        CommandErrorPayload {
            detail: self.user_message(),
            status: self.status_code(),
        }
        .serialize(serializer)
    }
}

pub type AppResult<T> = Result<T, AppError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_classification_covers_auth_and_excludes_quota() {
        assert!(AppError::AuthExpired {
            code: "401".into(),
            message: "Unauthorized".into()
        }
        .requires_login());
        assert!(is_auth_expired_payload("-1", "fail"));
        assert!(is_auth_expired_payload("401", "未授权"));
        assert!(is_auth_expired_payload("40100", "Token已经过期"));
        assert!(is_auth_expired_payload("500", "token无效"));
        assert!(is_auth_expired_payload("200", "暂未登录，请登录"));

        // Quota/permission messages must never be misclassified as auth expiry.
        assert!(!is_auth_expired_payload("500", "账号额度不足"));
        assert!(!is_auth_expired_payload("500", "金豆不足，无法下载"));
        assert!(!is_auth_expired_payload("500", "无下载权限"));

        assert!(is_deterministic_login_failure("400", "手机号或密码错误"));
        assert!(is_deterministic_login_failure("400", "请输入图形验证码"));
        assert!(!is_deterministic_login_failure("500", "服务繁忙，请稍后重试"));
    }
}
