//! 统一错误模型、确定性进程退出码与脱敏诊断信封。
//!
//! 本模块定义 [`CliError`]、[`CliErrorEnvelope`] 与 [`SanitizedRequestContext`]，
//! 将上游 [`zzu::Error`]、[`clap::Error`] 及本地校验与安全门禁异常映射为稳定的退出码与结构化错误响应。
//! 转换 HTTP 诊断上下文时，彻底丢弃服务端原始响应体并二次剥离 URL 中的查询串、片段与认证凭据。

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use url::Url;
use zzu::{AuthenticationErrorKind, RequestContext, TransportErrorKind};

/// 命令执行成功时的进程退出码。
pub(crate) const EXIT_OK: u8 = 0;
/// 远端拒绝、HTTP 异常、解码失败、加解密错误、保险库故障或未知扣款结果的退出码。
pub(crate) const EXIT_GENERAL: u8 = 1;
/// 参数语法错误、输入校验失败、非交互缺参或未确认写操作的退出码。
pub(crate) const EXIT_INVALID_INPUT: u8 = 2;
/// 未登录、令牌过期、凭据无效的退出码。
pub(crate) const EXIT_AUTH_REQUIRED: u8 = 3;
/// 登录或自动续期触发短信多因素认证（MFA）的退出码。
pub(crate) const EXIT_MFA_REQUIRED: u8 = 4;
/// 网络连接失败、超时或其他可重试传输故障的退出码。
pub(crate) const EXIT_TRANSPORT: u8 = 5;
/// 目标资源、订单号或命令路径不存在的退出码。
pub(crate) const EXIT_NOT_FOUND: u8 = 7;

/// CLI 对外公开的机器错误码，按恢复方式映射到进程退出码。
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(inline, transform = compact_error_codes)]
pub(crate) enum ErrorCode {
    /// 参数格式或取值无效。
    InvalidInput,
    /// 缺少必填输入。
    MissingRequiredInput,
    /// 请求的输出字段不存在。
    UnknownField,
    /// 写操作尚未确认。
    ConfirmationRequired,
    /// 尚未登录。
    NotAuthenticated,
    /// 登录令牌已过期。
    TokenExpired,
    /// 登录凭据无效。
    InvalidCredentials,
    /// 需要多因素认证。
    MfaRequired,
    /// 多因素认证会话无效。
    InvalidMfaState,
    /// 多因素认证校验失败。
    MfaVerificationFailed,
    /// 请求超时。
    Timeout,
    /// 连接失败。
    Connection,
    /// 其他传输故障。
    Transport,
    /// 目标资源或命令路径不存在。
    NotFound,
    /// HTTP 状态异常。
    Http,
    /// 数据编解码失败。
    Decode,
    /// 加解密失败。
    Crypto,
    /// 远端拒绝请求或发生其他执行错误。
    Remote,
    /// 本地输入输出失败。
    LocalIo,
    /// 凭据保险库操作失败。
    VaultError,
    /// 扣款结果未知，需先核账。
    PaymentOutcomeUnknown,
}

// schemars 会将带文档的单元变体展开为 oneOf，将其还原为字符串枚举。
fn compact_error_codes(schema: &mut schemars::Schema) {
    if let Some(variants) = schema.get("oneOf").and_then(serde_json::Value::as_array) {
        let codes = variants
            .iter()
            .map(|variant| variant["const"].clone())
            .collect::<Vec<_>>();
        *schema = schemars::json_schema!({"type": "string", "enum": codes});
    }
}

impl ErrorCode {
    /// 返回与 JSON 序列化一致的稳定名称。
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::MissingRequiredInput => "missing_required_input",
            Self::UnknownField => "unknown_field",
            Self::ConfirmationRequired => "confirmation_required",
            Self::NotAuthenticated => "not_authenticated",
            Self::TokenExpired => "token_expired",
            Self::InvalidCredentials => "invalid_credentials",
            Self::MfaRequired => "mfa_required",
            Self::InvalidMfaState => "invalid_mfa_state",
            Self::MfaVerificationFailed => "mfa_verification_failed",
            Self::Timeout => "timeout",
            Self::Connection => "connection",
            Self::Transport => "transport",
            Self::NotFound => "not_found",
            Self::Http => "http",
            Self::Decode => "decode",
            Self::Crypto => "crypto",
            Self::Remote => "remote",
            Self::LocalIo => "local_io",
            Self::VaultError => "vault_error",
            Self::PaymentOutcomeUnknown => "payment_outcome_unknown",
        }
    }

    /// 返回调用方可据以选择恢复操作的进程退出码。
    #[must_use]
    pub(crate) const fn exit_code(self) -> u8 {
        match self {
            Self::InvalidInput
            | Self::MissingRequiredInput
            | Self::UnknownField
            | Self::ConfirmationRequired => EXIT_INVALID_INPUT,
            Self::NotAuthenticated | Self::TokenExpired | Self::InvalidCredentials => {
                EXIT_AUTH_REQUIRED
            }
            Self::MfaRequired | Self::InvalidMfaState | Self::MfaVerificationFailed => {
                EXIT_MFA_REQUIRED
            }
            Self::Timeout | Self::Connection | Self::Transport => EXIT_TRANSPORT,
            Self::NotFound => EXIT_NOT_FOUND,
            Self::Http
            | Self::Decode
            | Self::Crypto
            | Self::Remote
            | Self::LocalIo
            | Self::VaultError
            | Self::PaymentOutcomeUnknown => EXIT_GENERAL,
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 统一错误类型为 [`CliError`] 的结果别名。
pub(crate) type CliResult<T> = Result<T, CliError>;

/// 非 TTY 或 JSON 模式下输出至 `stderr` 的结构化错误信封。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CliErrorEnvelope {
    /// 稳定的机器可读错误码（`snake_case`）。
    pub(crate) code: ErrorCode,
    /// 与进程退出码一致的整数值（`1`、`2`、`3`、`4`、`5`、`7`）。
    pub(crate) exit_code: u8,
    /// 简洁准确的中文错误主消息。
    pub(crate) message: String,
    /// 原样重试是否可能恢复（网络抖动为 `true`，参数、认证与非幂等异常为 `false`）。
    #[serde(rename = "retryable")]
    pub(crate) is_retryable: bool,
    /// 是否需要人类在交互式终端介入或确认。
    #[serde(rename = "humanActionRequired")]
    pub(crate) is_human_action_required: bool,
    /// 可操作的恢复指引。
    pub(crate) remediation: String,
    /// 推荐执行的下一步候选命令列表。
    pub(crate) next_commands: Vec<String>,
    /// HTTP 请求诊断摘要；非网络错误时省略。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) request: Option<SanitizedRequestContext>,
}

/// 脱敏后的 HTTP 请求诊断上下文（仅保留响应体字节数与去除查询参数的 URL）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SanitizedRequestContext {
    /// HTTP 请求方法（如 `"GET"`、`"POST"`）。
    pub(crate) method: String,
    /// 已剥离查询参数、片段与用户信息的目标 URL。
    pub(crate) url: String,
    /// 服务端返回的 HTTP 状态码；建立连接失败时为 `null`。
    pub(crate) status_code: Option<u16>,
    /// 服务端 JSON 报文中的业务错误码文本。
    pub(crate) error_code: Option<String>,
    /// 原始响应体字节长度；未读取响应体时为 `null`。
    pub(crate) response_body_bytes: Option<usize>,
}

impl SanitizedRequestContext {
    /// 从上游 [`RequestContext`] 构造脱敏后的诊断摘要，丢弃响应体原文并清洗 URL。
    #[must_use]
    pub(crate) fn from_zzu(context: &RequestContext) -> Self {
        Self {
            method: context.method.clone(),
            url: sanitize_url(&context.url),
            status_code: context.status_code,
            error_code: context.error_code.clone(),
            response_body_bytes: context.response_body.as_ref().map(String::len),
        }
    }
}

/// 剥离 URL 中的查询参数、片段与内嵌用户凭据，仅保留协议、主机、端口与路径。
#[must_use]
pub(crate) fn sanitize_url(raw: &str) -> String {
    if let Ok(mut parsed) = Url::parse(raw) {
        parsed.set_query(None);
        parsed.set_fragment(None);
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        return parsed.into();
    }

    let without_query = raw.split(['?', '#']).next().unwrap_or(raw);
    if let Some((scheme, rest)) = without_query.split_once("://") {
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let (authority, path) = rest.split_at(authority_end);
        let cleaned_authority = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        return format!("{scheme}://{cleaned_authority}{path}");
    }
    without_query.to_owned()
}

/// CLI 顶层统一错误类型，内部通过堆分配封装 [`CliErrorEnvelope`] 以保持 [`CliResult`] 栈帧紧凑。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CliError {
    envelope: Box<CliErrorEnvelope>,
}

impl CliError {
    /// 创建基础错误实例，默认不可重试且无需人类介入。
    #[must_use]
    pub(crate) fn new(
        code: ErrorCode,
        message: impl Into<String>,
        remediation: impl Into<String>,
    ) -> Self {
        Self {
            envelope: Box::new(CliErrorEnvelope {
                code,
                exit_code: code.exit_code(),
                message: message.into(),
                is_retryable: false,
                is_human_action_required: false,
                remediation: remediation.into(),
                next_commands: Vec::new(),
                request: None,
            }),
        }
    }

    /// 返回机器可读错误码。
    #[must_use]
    pub(crate) fn code(&self) -> ErrorCode {
        self.envelope.code
    }

    /// 返回对应的进程退出码。
    #[must_use]
    pub(crate) fn exit_code(&self) -> u8 {
        self.envelope.exit_code
    }

    /// 返回中文错误主消息。
    #[must_use]
    pub(crate) fn message(&self) -> &str {
        &self.envelope.message
    }

    pub(crate) fn after_success(mut self, receipt: impl std::fmt::Display) -> Self {
        self.envelope.message = format!("{receipt}。本地保存失败：{}", self.envelope.message);
        self.envelope.is_retryable = false;
        self.envelope.is_human_action_required = true;
        self.envelope.next_commands.clear();
        self
    }

    /// 判断原样重试是否可能恢复。
    #[must_use]
    #[cfg(test)]
    pub(crate) fn is_retryable(&self) -> bool {
        self.envelope.is_retryable
    }

    /// 判断是否需要人类在终端介入或确认。
    #[must_use]
    #[cfg(test)]
    pub(crate) fn is_human_action_required(&self) -> bool {
        self.envelope.is_human_action_required
    }

    /// 返回内部完整的结构化错误信封引用。
    #[must_use]
    pub(crate) fn envelope(&self) -> &CliErrorEnvelope {
        &self.envelope
    }

    /// 设置是否可原样重试。
    #[must_use]
    pub(crate) fn with_retryable(mut self, is_retryable: bool) -> Self {
        self.envelope.is_retryable = is_retryable;
        self
    }

    /// 设置是否需要人类介入。
    #[must_use]
    pub(crate) fn with_human_action_required(mut self, is_required: bool) -> Self {
        self.envelope.is_human_action_required = is_required;
        self
    }

    /// 附加推荐的下一步候选命令列表。
    #[must_use]
    pub(crate) fn with_next_commands(
        mut self,
        commands: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.envelope.next_commands = commands.into_iter().map(Into::into).collect();
        self
    }

    /// 附加脱敏后的 HTTP 请求诊断摘要。
    #[must_use]
    pub(crate) fn with_request(mut self, request: SanitizedRequestContext) -> Self {
        self.envelope.request = Some(request);
        self
    }

    /// 构造退出码 `2` 的输入参数错误。
    #[must_use]
    pub(crate) fn invalid_input(
        message: impl Into<String>,
        remediation: impl Into<String>,
    ) -> Self {
        Self::new(ErrorCode::InvalidInput, message, remediation)
    }

    /// 构造退出码 `2` 的必填输入缺失错误。
    #[must_use]
    pub(crate) fn missing_required_input(
        message: impl Into<String>,
        remediation: impl Into<String>,
    ) -> Self {
        Self::new(ErrorCode::MissingRequiredInput, message, remediation)
    }

    /// 构造退出码 `2` 的未知 `--fields` 字段错误。
    #[must_use]
    pub(crate) fn unknown_field(
        message: impl Into<String>,
        remediation: impl Into<String>,
    ) -> Self {
        Self::new(ErrorCode::UnknownField, message, remediation)
    }

    /// 构造退出码 `2` 的非交互写操作确认门禁错误。
    #[must_use]
    pub(crate) fn confirmation_required(
        message: impl Into<String>,
        remediation: impl Into<String>,
    ) -> Self {
        Self::new(ErrorCode::ConfirmationRequired, message, remediation)
    }

    /// 构造退出码 `3` 的未登录错误。
    #[must_use]
    pub(crate) fn not_authenticated(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::NotAuthenticated,
            message,
            "请在交互终端运行 zzu auth login，或配合 --password-stdin、ZZU_PASSWORD_FILE 登录。",
        )
        .with_human_action_required(true)
        .with_next_commands(["zzu auth login"])
    }

    /// 构造退出码 `3` 的令牌过期错误。
    #[must_use]
    pub(crate) fn token_expired(message: impl Into<String>, has_saved_password: bool) -> Self {
        let next = if has_saved_password {
            "zzu auth relogin"
        } else {
            "zzu auth login"
        };
        let remediation = if has_saved_password {
            "当前账号已关闭自动重登，请显式执行 zzu auth relogin 刷新会话。"
        } else {
            "令牌已过期且本地未保存密码，请重新执行 zzu auth login。"
        };
        Self::new(ErrorCode::TokenExpired, message, remediation)
            .with_human_action_required(true)
            .with_next_commands([next])
    }

    /// 构造退出码 `3` 的凭据错误。
    #[must_use]
    pub(crate) fn invalid_credentials(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::InvalidCredentials,
            message,
            "请核对账号与密码后重新运行 zzu auth login。",
        )
        .with_human_action_required(true)
        .with_next_commands(["zzu auth login"])
    }

    /// 构造退出码 `4` 的 MFA 必填错误。
    #[must_use]
    pub(crate) fn mfa_required(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::MfaRequired,
            message,
            "当前账号需要短信多因素认证，请在交互式终端执行 zzu auth login 完成验证并勾选信任设备。",
        )
        .with_human_action_required(true)
        .with_next_commands(["zzu auth login --trust-device"])
    }

    /// 构造退出码 `5` 的超时错误（可重试）。
    #[must_use]
    pub(crate) fn timeout(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::Timeout,
            message,
            "请检查校园网连通性，或在需要时通过 --timeout-ms 调大超时时限后重试。",
        )
        .with_retryable(true)
    }

    /// 构造退出码 `7` 的资源不存在错误。
    #[must_use]
    pub(crate) fn not_found(message: impl Into<String>, remediation: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message, remediation)
    }

    /// 构造退出码 `1` 的保险库存储故障错误。
    #[must_use]
    pub(crate) fn vault_error(message: impl Into<String>, remediation: impl Into<String>) -> Self {
        Self::new(ErrorCode::VaultError, message, remediation).with_human_action_required(true)
    }

    /// 构造退出码 `1` 的在途扣款结果未知错误，强制禁止原样重试并指引核账。
    #[must_use]
    pub(crate) fn payment_outcome_unknown(message: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::PaymentOutcomeUnknown,
            message,
            "扣款请求已发出但未收到明确回执，严禁原样重试；请立即查询今日流水与校园卡余额核对扣款状态。",
        )
        .with_retryable(false)
        .with_human_action_required(true)
        .with_next_commands(["zzu ecard bills --today", "zzu ecard balance"])
    }

    /// 将 `clap` 命令行参数解析错误转换为退出码 `2` 的结构化错误。
    #[must_use]
    pub(crate) fn from_clap(error: &clap::Error, command: &str) -> Self {
        use clap::error::{ContextKind, ContextValue, ErrorKind};

        if matches!(
            error.kind(),
            ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand | ErrorKind::MissingSubcommand
        ) {
            return Self::invalid_input(
                format!("{command} 缺少子命令"),
                format!("请运行 {command} --help 查看可用子命令。"),
            )
            .with_next_commands([format!("{command} --help")]);
        }
        let raw_message = error.render().to_string();
        let concise = extract_clap_error_summary(&raw_message);
        let message = format!("命令行参数无效：{concise}");
        let mut suggestions = Vec::new();
        for (kind, value) in error.context() {
            match (kind, value) {
                (ContextKind::SuggestedSubcommand, ContextValue::Strings(names)) => {
                    suggestions.extend(names.iter().map(|name| format!("{command} {name}")));
                }
                (ContextKind::SuggestedArg, ContextValue::String(flag)) => {
                    suggestions.push(format!("{command} {flag}"));
                }
                (ContextKind::SuggestedValue, ContextValue::String(value)) => {
                    let arg = error
                        .get(ContextKind::InvalidArg)
                        .map(ToString::to_string)
                        .unwrap_or_default();
                    let flag = arg
                        .split_whitespace()
                        .next()
                        .filter(|name| name.starts_with('-'));
                    let option = flag.map_or(String::new(), |name| format!("{name} "));
                    suggestions.push(format!("{command} {option}{value}"));
                }
                _ => {}
            }
        }
        if !suggestions.is_empty() {
            return Self::invalid_input(
                message,
                format!("请检查拼写，可能想输入「{}」。", suggestions.join("」或「")),
            )
            .with_next_commands(suggestions);
        }
        Self::invalid_input(
            message,
            "请检查命令参数拼写与必填标志，或执行 zzu --help / zzu schema 查看契约。",
        )
        .with_next_commands(["zzu schema"])
    }

    /// 将上游 [`zzu::Error`] 转换为确定性退出码与脱敏 [`CliError`]。
    #[must_use]
    pub(crate) fn from_zzu(error: &zzu::Error) -> Self {
        let request = error.request().map(SanitizedRequestContext::from_zzu);
        let mapped = match error {
            zzu::Error::Transport(details) => match details.kind() {
                TransportErrorKind::Timeout => Self::timeout(details.message()),
                TransportErrorKind::Connection => Self::new(
                    ErrorCode::Connection,
                    details.message(),
                    "无法连接校园服务，请检查网络或代理设置后重试。",
                )
                .with_retryable(true),
                _ => Self::new(
                    ErrorCode::Transport,
                    details.message(),
                    "网络传输异常，请稍后重试。",
                )
                .with_retryable(true),
            },
            zzu::Error::Http(details) => Self::new(
                ErrorCode::Http,
                details.message(),
                "远端服务返回异常 HTTP 状态，请稍后核查服务可用性。",
            ),
            zzu::Error::Decode(details) => Self::new(
                ErrorCode::Decode,
                format_decode_message(details),
                "服务端响应结构与预期不符，请确认服务状态或升级客户端。",
            ),
            zzu::Error::InvalidInput(details) => {
                Self::invalid_input(details.message(), "请修正输入参数格式后重试。")
            }
            zzu::Error::Authentication(details) => match details.kind() {
                AuthenticationErrorKind::InvalidCredentials => {
                    Self::invalid_credentials(details.message())
                }
                AuthenticationErrorKind::NotAuthenticated => {
                    Self::not_authenticated(details.message())
                }
                AuthenticationErrorKind::TokenExpired => {
                    Self::token_expired(details.message(), false)
                }
                AuthenticationErrorKind::MfaRequired => Self::mfa_required(details.message()),
                AuthenticationErrorKind::InvalidMfaState => Self::new(
                    ErrorCode::InvalidMfaState,
                    details.message(),
                    "多因素认证会话状态已失效，请重新执行 zzu auth login。",
                )
                .with_human_action_required(true)
                .with_next_commands(["zzu auth login"]),
                AuthenticationErrorKind::MfaVerificationFailed => Self::new(
                    ErrorCode::MfaVerificationFailed,
                    details.message(),
                    "短信验证码校验失败，请重新核对验证码或重新发起登录。",
                )
                .with_human_action_required(true)
                .with_next_commands(["zzu auth login"]),
                _ => Self::new(
                    ErrorCode::NotAuthenticated,
                    details.message(),
                    "身份认证未通过，请重新执行 zzu auth login。",
                )
                .with_human_action_required(true)
                .with_next_commands(["zzu auth login"]),
            },
            zzu::Error::Remote(details) => Self::new(
                ErrorCode::Remote,
                details.message(),
                "远端业务接口拒绝本次请求，请根据错误说明调整参数或状态。",
            ),
            zzu::Error::NotFound(details) => Self::not_found(
                details.message(),
                "未找到指定资源，请先查询目录列表确认目标标识。",
            ),
            zzu::Error::Crypto(details) => Self::new(
                ErrorCode::Crypto,
                details.message(),
                "加密或解密处理失败，请重试或检查本地凭据完整性。",
            ),
            _ => Self::new(
                ErrorCode::Remote,
                error.message(),
                "发生未归类的客户端错误，请稍后重试。",
            ),
        };

        if let Some(sanitized) = request {
            mapped.with_request(sanitized)
        } else {
            mapped
        }
    }

    /// 仅在扣款请求后使用。缺少明确拒绝时，要求核账并禁止重试。
    #[must_use]
    pub(crate) fn into_payment_error(self) -> Self {
        let request = self.envelope().request.as_ref();
        let status = request.and_then(|context| context.status_code);
        let uncertain = match self.code() {
            ErrorCode::Timeout | ErrorCode::Transport | ErrorCode::Decode | ErrorCode::Crypto => {
                true
            }
            ErrorCode::Http => !matches!(status, Some(400..=407 | 409..=417 | 422 | 429)),
            _ => false,
        };
        if !uncertain {
            return self;
        }
        let mapped =
            Self::payment_outcome_unknown(format!("电费扣款结果未知（{}）", self.message()));
        match request {
            Some(context) => mapped.with_request(context.clone()),
            None => mapped,
        }
    }
}

fn format_decode_message(details: &zzu::DecodeError) -> String {
    match details.path().filter(|path| !path.trim().is_empty()) {
        Some(path) => format!("{}（字段路径：{path}）", details.message()),
        None => details.message().to_owned(),
    }
}

fn extract_clap_error_summary(raw_message: &str) -> String {
    let mut parts = Vec::new();
    for line in raw_message.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !parts.is_empty() {
                break;
            }
            continue;
        }
        if !parts.is_empty()
            && (trimmed.starts_with("Usage:")
                || trimmed.starts_with("tip:")
                || trimmed.starts_with("For more information"))
        {
            break;
        }
        let cleaned = if parts.is_empty() {
            trimmed.trim_start_matches("error:").trim()
        } else {
            trimmed
        };
        if !cleaned.is_empty() {
            parts.push(cleaned);
        }
    }
    if parts.is_empty() {
        "命令行参数解析失败".to_owned()
    } else {
        parts.join(" ")
    }
}

impl From<zzu::Error> for CliError {
    fn from(error: zzu::Error) -> Self {
        Self::from_zzu(&error)
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.envelope.message)
    }
}

impl std::error::Error for CliError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payment_errors_distinguish_rejections_from_gateway_failures() {
        for status in [400, 422, 408, 499, 502, 503, 504] {
            let error = CliError::new(ErrorCode::Http, "payment", "")
                .with_request(SanitizedRequestContext {
                    method: "POST".into(),
                    url: "https://example.org/utilities/pay".into(),
                    status_code: Some(status),
                    error_code: None,
                    response_body_bytes: None,
                })
                .into_payment_error();
            let expected = if matches!(status, 400 | 422) {
                ErrorCode::Http
            } else {
                ErrorCode::PaymentOutcomeUnknown
            };
            assert_eq!(error.code(), expected);
            assert_eq!(
                error.envelope().request.as_ref().unwrap().status_code,
                Some(status)
            );
            assert!(!error.is_retryable());
        }
        for code in [
            ErrorCode::Connection,
            ErrorCode::InvalidInput,
            ErrorCode::Remote,
        ] {
            assert_eq!(
                CliError::new(code, "", "").into_payment_error().code(),
                code
            );
        }
    }

    #[test]
    fn sanitize_url_strips_query_fragment_and_userinfo() {
        let raw = "https://user:s3cr3t@mail.v.zzu.edu.cn/coremail/main.jsp?sid=TOPSECRET123#inbox";
        let sanitized = sanitize_url(raw);
        assert_eq!(sanitized, "https://mail.v.zzu.edu.cn/coremail/main.jsp");
        assert!(!sanitized.contains("s3cr3t"));
        assert!(!sanitized.contains("TOPSECRET123"));
        assert!(!sanitized.contains("inbox"));

        let malformed = "not-a-valid://alice:pw@example.test/path?token=abc#frag";
        let sanitized_malformed = sanitize_url(malformed);
        assert_eq!(sanitized_malformed, "not-a-valid://example.test/path");
        assert!(!sanitized_malformed.contains("pw"));
        assert!(!sanitized_malformed.contains("abc"));
    }

    #[test]
    fn sanitized_request_context_drops_response_body_verbatim() {
        let secret_body = r#"{"userToken":"eyJhbGciOiJSUzI1NiJ9.secret.sig","password":"my-pw"}"#;
        let raw_ctx = RequestContext {
            method: "POST".to_owned(),
            url: "https://cas.s.zzu.edu.cn/token/password/passwordLogin?token=leak#frag".to_owned(),
            status_code: Some(401),
            error_code: Some("401".to_owned()),
            response_body: Some(secret_body.to_owned()),
        };

        let sanitized = SanitizedRequestContext::from_zzu(&raw_ctx);
        assert_eq!(sanitized.method, "POST");
        assert_eq!(
            sanitized.url,
            "https://cas.s.zzu.edu.cn/token/password/passwordLogin"
        );
        assert_eq!(sanitized.status_code, Some(401));
        assert_eq!(sanitized.response_body_bytes, Some(secret_body.len()));

        let err = CliError::invalid_credentials("认证失败").with_request(sanitized);
        let serialized = serde_json::to_string(err.envelope()).expect("serialize error envelope");
        let debug_repr = format!("{err:?}");
        let display_repr = err.to_string();

        for secret in ["eyJhbGciOiJSUzI1NiJ9", "my-pw", "token=leak", "#frag"] {
            assert!(!serialized.contains(secret), "serialized leaked {secret}");
            assert!(!debug_repr.contains(secret), "debug leaked {secret}");
            assert!(!display_repr.contains(secret), "display leaked {secret}");
        }
    }

    #[test]
    fn error_exit_codes_and_envelope_serialization_match_contract() {
        let payment_err = CliError::payment_outcome_unknown("扣款请求超时");
        assert_eq!(payment_err.exit_code(), EXIT_GENERAL);
        assert_eq!(payment_err.code(), ErrorCode::PaymentOutcomeUnknown);
        assert!(!payment_err.is_retryable());
        assert!(payment_err.is_human_action_required());
        assert_eq!(
            payment_err.envelope().next_commands,
            vec!["zzu ecard bills --today", "zzu ecard balance"]
        );

        let value = serde_json::to_value(payment_err.envelope()).expect("to json value");
        assert_eq!(value["code"], "payment_outcome_unknown");
        assert_eq!(value["exitCode"], 1);
        assert_eq!(value["retryable"], false);
        assert_eq!(value["humanActionRequired"], true);
        assert!(value.get("request").is_none());

        assert_eq!(
            CliError::invalid_input("bad", "fix").exit_code(),
            EXIT_INVALID_INPUT
        );
        assert_eq!(
            CliError::not_authenticated("no login").exit_code(),
            EXIT_AUTH_REQUIRED
        );
        assert_eq!(CliError::mfa_required("sms").exit_code(), EXIT_MFA_REQUIRED);
        assert_eq!(CliError::timeout("slow").exit_code(), EXIT_TRANSPORT);
        assert!(CliError::timeout("slow").is_retryable());
        assert_eq!(
            CliError::not_found("missing", "check").exit_code(),
            EXIT_NOT_FOUND
        );
    }

    #[test]
    fn from_clap_preserves_missing_required_argument_names() {
        use clap::Parser as _;

        let err = crate::cli::Cli::try_parse_from(["zzu", "ecard", "recharge-energy"])
            .expect_err("missing --amount must fail");
        let cli_err = CliError::from_clap(&err, "zzu ecard recharge-energy");
        assert_eq!(cli_err.exit_code(), EXIT_INVALID_INPUT);
        assert!(
            cli_err.message().contains("--amount"),
            "多行缺参报错应保留缺失的参数名，实际为：{}",
            cli_err.message()
        );
    }
}
