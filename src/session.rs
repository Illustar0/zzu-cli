//! 会话运行时编排、五大领域异步端口、15 分钟令牌预检状态机与测试桩底座。
//!
//! 本模块定义 [`CampusBackend`] 及 [`AuthPort`]、[`EasPort`]、[`EcardPort`]、[`MailPort`]、[`NetPort`] 领域接口
//! 与统一执行上下文 [`AppContext`]：
//! - 本地解析 JWT `exp` 字段执行 15 分钟（900 秒）寿命预检；关闭自动重登时不静默执行密码重登。
//! - `GlobalArgs::timeout_ms` 仅作用于 [`NativeZzuBackend`] 的单次网络调用，不限制终端交互等待时间。
//! - 在 `#[cfg(test)]` 下提供 `test_util::StubBackend` 与 `test_util::TestHarness`，用于离线单元测试。

use std::{
    collections::BTreeMap,
    fmt,
    future::Future,
    net::{IpAddr, Ipv4Addr},
    pin::Pin,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use jiff::{Timestamp, ZonedDateTime, civil::Date, tz::TimeZone};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use tokio::time::timeout;
use zzu::{
    auth::{CasClient, DevicePage, PersonalInfo, Service, SmsChallenge, Tokens},
    eas::{
        ClassroomCatalog, ClassroomFetchOptions, ClassroomOccupancy, ClassroomPage, ClassroomQuery,
        Exam, ProgramCompletion, Semester, Timetable, TimetableOptions, Transcript,
        UndergradEasClient,
    },
    ecard::{
        EcardClient, EnergyAccount, PaymentChannel, RechargeConfig, RechargeOrder, RoomId,
        Transaction, TransactionQuery,
    },
    mail::{MailClient, MailMessagePage},
    network::{OnlineDevice, SelfServiceClient, local_ip},
};

use crate::{
    cli::{GlobalArgs, TokenState},
    config::{AppConfig, AppPaths, EnvSnapshot},
    error::{CliError, CliResult, ErrorCode},
    output::OutputEngine,
    vault::{VaultPayload, VaultStore, read_secret_from_file},
};

/// 上游 `CasClient::login` 要求本地复用令牌的最小剩余寿命阈值（15 分钟 = 900 秒）。
pub(crate) const TOKEN_REUSE_MARGIN_SECS: i64 = 900;

/// 异步领域端口统一使用的对象安全 Future 别名。
pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// ---------------------------------------------------------------------------
// JWT 本地寿命预检纯函数
// ---------------------------------------------------------------------------

/// 本地对缓存 `Tokens` 执行 15 分钟寿命预检后的评估结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TokenInspection {
    /// `userToken` 剩余有效期大于 900 秒且 `refreshToken` 未过期，可在本地直接复用。
    Reusable {
        /// `userToken` 过期时间（`Asia/Shanghai`）。
        expires_at: ZonedDateTime,
        /// `refreshToken` 过期时间（`Asia/Shanghai`）。
        refresh_expires_at: ZonedDateTime,
    },
    /// `userToken` 尚未过期，但剩余有效期不超过 900 秒；直接传入 SDK 会触发密码重登，须走显式重登策略。
    ExpiringSoon {
        /// `userToken` 过期时间（`Asia/Shanghai`）。
        expires_at: ZonedDateTime,
        /// `refreshToken` 过期时间（`Asia/Shanghai`）。
        refresh_expires_at: ZonedDateTime,
    },
    /// 任一令牌已超过有效期或 JWT 结构无法解析。
    Expired {
        /// 若可解析，记录 `userToken` 过期时间。
        expires_at: Option<ZonedDateTime>,
        /// 若可解析，记录 `refreshToken` 过期时间。
        refresh_expires_at: Option<ZonedDateTime>,
    },
}

impl TokenInspection {
    /// 判断令牌是否可在本地直接复用。
    #[must_use]
    pub(crate) const fn is_reusable(&self) -> bool {
        matches!(self, Self::Reusable { .. })
    }

    /// 转换为 `zzu auth status` 使用的 [`TokenState`] 枚举。
    #[must_use]
    pub(crate) const fn token_state(&self) -> TokenState {
        match self {
            Self::Reusable { .. } => TokenState::Valid,
            Self::ExpiringSoon { .. } => TokenState::ExpiringSoon,
            Self::Expired { .. } => TokenState::Expired,
        }
    }

    /// 返回 `userToken` 的解析过期时间（若可用）。
    #[must_use]
    pub(crate) const fn expires_at(&self) -> Option<&ZonedDateTime> {
        match self {
            Self::Reusable { expires_at, .. } | Self::ExpiringSoon { expires_at, .. } => {
                Some(expires_at)
            }
            Self::Expired { expires_at, .. } => expires_at.as_ref(),
        }
    }

    /// 返回 `refreshToken` 的解析过期时间（若可用）。
    #[must_use]
    pub(crate) const fn refresh_expires_at(&self) -> Option<&ZonedDateTime> {
        match self {
            Self::Reusable {
                refresh_expires_at, ..
            }
            | Self::ExpiringSoon {
                refresh_expires_at, ..
            } => Some(refresh_expires_at),
            Self::Expired {
                refresh_expires_at, ..
            } => refresh_expires_at.as_ref(),
        }
    }
}

/// 纯函数：在本地解析 `userToken` 与 `refreshToken` 的 `exp` 声明并对照 900 秒阈值评估寿命。
#[must_use]
pub(crate) fn inspect_tokens(tokens: &Tokens, now_epoch_secs: i64) -> TokenInspection {
    let user_exp = parse_jwt_exp(&tokens.user_token);
    let refresh_exp = parse_jwt_exp(&tokens.refresh_token);
    let user_zoned = user_exp.and_then(epoch_to_shanghai_zoned);
    let refresh_zoned = refresh_exp.and_then(epoch_to_shanghai_zoned);

    let (Some(u_exp), Some(r_exp), Some(u_zoned), Some(r_zoned)) = (
        user_exp,
        refresh_exp,
        user_zoned.clone(),
        refresh_zoned.clone(),
    ) else {
        return TokenInspection::Expired {
            expires_at: user_zoned,
            refresh_expires_at: refresh_zoned,
        };
    };

    if u_exp > now_epoch_secs + TOKEN_REUSE_MARGIN_SECS && r_exp > now_epoch_secs {
        return TokenInspection::Reusable {
            expires_at: u_zoned,
            refresh_expires_at: r_zoned,
        };
    }

    if u_exp > now_epoch_secs && r_exp > now_epoch_secs {
        return TokenInspection::ExpiringSoon {
            expires_at: u_zoned,
            refresh_expires_at: r_zoned,
        };
    }

    TokenInspection::Expired {
        expires_at: Some(u_zoned),
        refresh_expires_at: Some(r_zoned),
    }
}

/// 解析 JWT 第二段 `Base64URL` 载荷中的 `exp` Unix 秒级时间戳。
#[must_use]
pub(crate) fn parse_jwt_exp(jwt: &str) -> Option<i64> {
    #[derive(Deserialize)]
    struct Claims {
        exp: i64,
    }
    let payload_segment = jwt.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(payload_segment.as_bytes()).ok()?;
    let claims: Claims = serde_json::from_slice(&decoded).ok()?;
    Some(claims.exp)
}

/// 将 Unix 秒级时间戳转换为 `Asia/Shanghai` 时区的 [`ZonedDateTime`]。
#[must_use]
pub(crate) fn epoch_to_shanghai_zoned(epoch_secs: i64) -> Option<ZonedDateTime> {
    let ts = Timestamp::from_second(epoch_secs).ok()?;
    let tz = TimeZone::get("Asia/Shanghai").ok()?;
    Some(ts.to_zoned_datetime(tz))
}

// ---------------------------------------------------------------------------
// 领域端口参数封装（遵守 1～3 显式参数红线）
// ---------------------------------------------------------------------------

/// 创建 CAS 认证会话的规格参数（隐藏密码原文）。
#[derive(Clone)]
pub(crate) struct AuthClientSpec {
    /// 学号或工号。
    pub(crate) account: String,
    /// CAS 登录密码（仅本地复用令牌时可为空字符串）。
    pub(crate) password: SecretString,
    /// 设备唯一标识。
    pub(crate) device_id: String,
}

impl fmt::Debug for AuthClientSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthClientSpec")
            .field("account", &self.account)
            .field("device_id", &self.device_id)
            .field("has_password", &!self.password.expose_secret().is_empty())
            .finish()
    }
}

/// 教务教室占用单页查询参数对象。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ClassroomPageRequest {
    /// 教室查询条件。
    pub(crate) query: ClassroomQuery,
    /// 页码（从 1 开始）。
    pub(crate) page: u32,
    /// 每页条数（省略时由上游使用默认值 44）。
    pub(crate) page_size: Option<u32>,
}

/// 校园卡账单流水分页查询参数对象。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TransactionsRequest {
    /// 日期区间与交易类别筛选条件。
    pub(crate) query: TransactionQuery,
    /// 页码（从 1 开始）。
    pub(crate) page: u32,
    /// 每页条数（省略时由上游使用默认值 30）。
    pub(crate) page_size: Option<u32>,
}

/// 宿舍电费扣款请求参数对象（[`fmt::Debug`] 隐藏支付密码）。
#[derive(Clone)]
pub(crate) struct EnergyPaymentRequest {
    /// 目标宿舍房间号。
    pub(crate) room: RoomId,
    /// 充值金额（单位：元）。
    pub(crate) amount: Decimal,
    /// 校园卡 6 位支付密码。
    pub(crate) payment_password: SecretString,
}

impl fmt::Debug for EnergyPaymentRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnergyPaymentRequest")
            .field("room", &self.room)
            .field("amount", &self.amount)
            .field(
                "has_payment_password",
                &!self.payment_password.expose_secret().is_empty(),
            )
            .finish()
    }
}

/// 校园网自助服务登录凭据对象（[`fmt::Debug`] 隐藏密码）。
#[derive(Clone)]
pub(crate) struct SelfServiceAuth {
    /// 自助服务根地址。
    pub(crate) base_url: String,
    /// 校园网账号。
    pub(crate) account: String,
    /// 校园网密码。
    pub(crate) password: SecretString,
}

impl fmt::Debug for SelfServiceAuth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SelfServiceAuth")
            .field("base_url", &self.base_url)
            .field("account", &self.account)
            .finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------
// 五大领域异步端口与 CampusBackend
// ---------------------------------------------------------------------------

/// 统一身份认证（CAS）领域异步端口。
pub(crate) trait AuthPort: Send + Sync {
    /// 使用已认证的 [`AuthPort`] 建立本科教务会话。
    fn open_eas(&self) -> BoxFuture<'_, CliResult<Box<dyn EasPort>>>;

    /// 使用已认证的 [`AuthPort`] 建立校园卡会话。
    fn open_ecard(&self) -> BoxFuture<'_, CliResult<Box<dyn EcardPort>>>;

    /// 使用已认证的 [`AuthPort`] 建立校园邮箱会话。
    fn open_mail(&self) -> BoxFuture<'_, CliResult<Box<dyn MailPort>>>;

    /// 返回当前会话使用的设备标识。
    fn device_id(&self) -> &str;

    /// 预置外部持久化的令牌对。
    fn set_tokens(&self, tokens: Tokens) -> BoxFuture<'_, CliResult<()>>;

    /// 读取当前会话缓存的令牌对副本。
    fn tokens(&self) -> BoxFuture<'_, Option<Tokens>>;

    /// 登录或复用有效令牌激活会话。
    fn login(&self) -> BoxFuture<'_, CliResult<()>>;

    /// 丢弃缓存令牌并强制密码重登。
    fn reauthenticate(&self) -> BoxFuture<'_, CliResult<()>>;

    /// 初始化短信 MFA 并获取脱敏手机号。
    fn prepare_sms(&self) -> BoxFuture<'_, CliResult<SmsChallenge>>;

    /// 请求服务端向绑定安全手机发送短信验证码。
    fn send_sms(&self) -> BoxFuture<'_, CliResult<SmsChallenge>>;

    /// 校验用户输入的短信验证码。
    fn verify_sms<'a>(&'a self, code: &'a str) -> BoxFuture<'a, CliResult<()>>;

    /// 更新指定设备的免 MFA 信任状态。
    fn set_device_trust<'a>(
        &'a self,
        device_id: &'a str,
        is_trusted: bool,
    ) -> BoxFuture<'a, CliResult<()>>;

    /// 分页查询历史登录设备。
    fn devices(&self, page: u32, page_size: Option<u32>) -> BoxFuture<'_, CliResult<DevicePage>>;

    /// 查询当前用户个人基础身份信息。
    fn user_info(&self) -> BoxFuture<'_, CliResult<PersonalInfo>>;

    /// 获取目标业务系统的单点登录 URL，票据不得写入日志。
    fn service_sso_url(&self, service: Service) -> BoxFuture<'_, CliResult<String>>;
}

/// 本科教务系统领域异步端口。
pub(crate) trait EasPort: Send + Sync {
    /// 返回教务登录时缓存的当前学期元数据。
    ///
    /// # Errors
    ///
    /// 会话尚未就绪时返回退出码 `3` 的 [`CliError`]。
    fn current_semester(&self) -> CliResult<Semester>;

    /// 查询全部可见学期列表。
    fn semesters(&self) -> BoxFuture<'_, CliResult<Vec<Semester>>>;

    /// 查询指定学期课表（`semester_id` 为 `None` 时取当前学期）。
    fn timetable(
        &self,
        semester_id: Option<i64>,
        options: TimetableOptions,
    ) -> BoxFuture<'_, CliResult<Timetable>>;

    /// 查询完整成绩单与累计专业绩点排名。
    fn transcript(&self) -> BoxFuture<'_, CliResult<Transcript>>;

    /// 查询尚未结束的待考安排。
    fn exams(&self) -> BoxFuture<'_, CliResult<Vec<Exam>>>;

    /// 查询各培养类别培养方案完成进度。
    fn program_completion(&self) -> BoxFuture<'_, CliResult<Vec<ProgramCompletion>>>;

    /// 查询教室占用筛选参照目录。
    fn classroom_catalog(&self) -> BoxFuture<'_, CliResult<ClassroomCatalog>>;

    /// 按页查询教室占用情况。
    fn classroom_occupancies_page<'a>(
        &'a self,
        req: &'a ClassroomPageRequest,
    ) -> BoxFuture<'a, CliResult<ClassroomPage>>;

    /// 并发拉取符合条件的全部教室占用情况。
    fn classroom_occupancies<'a>(
        &'a self,
        query: &'a ClassroomQuery,
        options: ClassroomFetchOptions,
    ) -> BoxFuture<'a, CliResult<Vec<ClassroomOccupancy>>>;
}

/// 校园卡与宿舍电控领域异步端口。
pub(crate) trait EcardPort: Send + Sync {
    /// 查询远端电控默认宿舍房间号。
    fn default_room(&self) -> BoxFuture<'_, CliResult<RoomId>>;

    /// 查询校园卡账户余额。
    fn balance(&self) -> BoxFuture<'_, CliResult<Decimal>>;

    /// 分页查询校园卡交易流水。
    fn transactions<'a>(
        &'a self,
        req: &'a TransactionsRequest,
    ) -> BoxFuture<'a, CliResult<Vec<Transaction>>>;

    /// 按上级位置编码逐级检索电控目录。
    fn locations<'a>(
        &'a self,
        parent: &'a str,
    ) -> BoxFuture<'a, CliResult<BTreeMap<String, String>>>;

    /// 查询指定宿舍或默认宿舍的电控账户详情。
    fn energy_account<'a>(
        &'a self,
        room: Option<&'a RoomId>,
    ) -> BoxFuture<'a, CliResult<EnergyAccount>>;

    /// 执行宿舍电费扣款充值（只发送一次，由调用方判定结果是否明确）。
    fn recharge_energy<'a>(
        &'a mut self,
        req: &'a EnergyPaymentRequest,
    ) -> BoxFuture<'a, CliResult<()>>;

    /// 查询可选充值面额与网页收银台开放状态。
    fn recharge_config(&self) -> BoxFuture<'_, CliResult<RechargeConfig>>;

    /// 创建校园卡网页充值订单。
    fn create_recharge_order(&mut self, amount: Decimal)
    -> BoxFuture<'_, CliResult<RechargeOrder>>;

    /// 查询指定订单在学校收银台的可用支付渠道。
    fn payment_channels<'a>(
        &'a self,
        order: &'a RechargeOrder,
    ) -> BoxFuture<'a, CliResult<Vec<PaymentChannel>>>;
}

/// 校园邮箱领域异步端口。
pub(crate) trait MailPort: Send + Sync {
    /// 获取网页版校园邮箱的入口 URL，会话信息不得写入日志。
    fn webmail_url(&self) -> BoxFuture<'_, CliResult<String>>;

    /// 查询收件箱未读邮件数。
    fn unread_count(&self) -> BoxFuture<'_, CliResult<u32>>;

    /// 分页查询收件箱邮件摘要列表。
    fn messages(
        &self,
        page: u32,
        page_size: Option<u32>,
    ) -> BoxFuture<'_, CliResult<MailMessagePage>>;
}

/// 校园网自助服务领域异步端口（不依赖 CAS 会话）。
pub(crate) trait NetPort: Send + Sync {
    /// 将主机名解析为首个可用 IPv4 地址（用于解析自助服务主机名以探测本机路由出口 IP）。
    fn resolve_ipv4<'a>(&'a self, host: &'a str, port: u16) -> BoxFuture<'a, CliResult<Ipv4Addr>>;

    /// 查询前往目标 IP 时系统路由选用的本机网卡地址。
    ///
    /// # Errors
    ///
    /// 路由探测或本地套接字绑定失败时返回退出码 `5` 的 [`CliError`]。
    fn local_ip(&self, target: IpAddr) -> CliResult<IpAddr>;

    /// 登录校园网自助服务并查询全部在线终端。
    fn self_service_devices<'a>(
        &'a self,
        auth: &'a SelfServiceAuth,
    ) -> BoxFuture<'a, CliResult<Vec<OnlineDevice>>>;

    /// 登录校园网自助服务并强制踢下指定在线终端。
    fn self_service_kick<'a>(
        &'a self,
        auth: &'a SelfServiceAuth,
        session_id: &'a str,
    ) -> BoxFuture<'a, CliResult<()>>;
}

/// 校园服务聚合后端接口：生产环境注入 [`NativeZzuBackend`]，测试环境注入 `test_util::StubBackend`。
pub(crate) trait CampusBackend: Send + Sync {
    /// 创建 CAS 认证端口实例。
    ///
    /// # Errors
    ///
    /// `device_id` 非法或底层 HTTP 客户端构造失败时返回 [`CliError`]。
    fn create_auth(&self, spec: &AuthClientSpec) -> CliResult<Box<dyn AuthPort>>;

    /// 返回校园网领域端口引用。
    fn net(&self) -> &dyn NetPort;
}

// ---------------------------------------------------------------------------
// 生产适配器：NativeZzuBackend（超时仅作用于单次网络调用）
// ---------------------------------------------------------------------------

/// 基于上游 `zzu` 异步客户端的真实校园服务后端。
#[derive(Debug)]
pub(crate) struct NativeZzuBackend {
    timeout: Duration,
    net: NativeNetPort,
}

impl NativeZzuBackend {
    /// 创建带单次网络超时时限的真实后端适配器。
    #[must_use]
    pub(crate) const fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            net: NativeNetPort { timeout },
        }
    }
}

async fn run_net_call<T, Fut>(limit: Duration, label: &str, fut: Fut) -> CliResult<T>
where
    Fut: Future<Output = zzu::Result<T>>,
{
    match timeout(limit, fut).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(CliError::from_zzu(&error)),
        Err(_) => Err(CliError::timeout(format!(
            "{label}超时（超过 {} ms）",
            limit.as_millis()
        ))),
    }
}

struct NativeAuthPort {
    cas: CasClient,
    timeout: Duration,
}

impl AuthPort for NativeAuthPort {
    fn open_eas(&self) -> BoxFuture<'_, CliResult<Box<dyn EasPort>>> {
        Box::pin(async move {
            let mut client = UndergradEasClient::new(self.cas.clone())
                .map_err(|error| CliError::from_zzu(&error))?;
            run_net_call(self.timeout, "登录本科教务系统", client.login()).await?;
            Ok(Box::new(NativeEasPort {
                client,
                timeout: self.timeout,
            }) as Box<dyn EasPort>)
        })
    }

    fn open_ecard(&self) -> BoxFuture<'_, CliResult<Box<dyn EcardPort>>> {
        Box::pin(async move {
            let mut client =
                EcardClient::new(self.cas.clone()).map_err(|error| CliError::from_zzu(&error))?;
            run_net_call(self.timeout, "登录校园卡服务", client.login()).await?;
            Ok(Box::new(NativeEcardPort {
                client,
                timeout: self.timeout,
            }) as Box<dyn EcardPort>)
        })
    }

    fn open_mail(&self) -> BoxFuture<'_, CliResult<Box<dyn MailPort>>> {
        Box::pin(async move {
            let mut client =
                MailClient::new(self.cas.clone()).map_err(|error| CliError::from_zzu(&error))?;
            run_net_call(self.timeout, "登录校园邮箱服务", client.login()).await?;
            Ok(Box::new(NativeMailPort {
                client,
                timeout: self.timeout,
            }) as Box<dyn MailPort>)
        })
    }

    fn device_id(&self) -> &str {
        self.cas.device_id()
    }

    fn set_tokens(&self, tokens: Tokens) -> BoxFuture<'_, CliResult<()>> {
        Box::pin(async move {
            self.cas.set_tokens(tokens).await.map_err(|error| {
                // 上游 CasClient::set_tokens 在令牌过期时返回 InvalidInput("Token 已过期")，
                // 此处按架构规范转换为退出码 3（token_expired），避免误报参数错误。
                if error.is_invalid_input() && error.message().contains("过期") {
                    CliError::token_expired(error.message(), false)
                } else {
                    CliError::from_zzu(&error)
                }
            })
        })
    }

    fn tokens(&self) -> BoxFuture<'_, Option<Tokens>> {
        Box::pin(async move { self.cas.tokens().await })
    }

    fn login(&self) -> BoxFuture<'_, CliResult<()>> {
        Box::pin(run_net_call(
            self.timeout,
            "统一身份认证登录",
            self.cas.login(),
        ))
    }

    fn reauthenticate(&self) -> BoxFuture<'_, CliResult<()>> {
        Box::pin(run_net_call(
            self.timeout,
            "统一身份认证重登",
            self.cas.reauthenticate(),
        ))
    }

    fn prepare_sms(&self) -> BoxFuture<'_, CliResult<SmsChallenge>> {
        Box::pin(run_net_call(
            self.timeout,
            "初始化短信验证码",
            self.cas.prepare_sms(),
        ))
    }

    fn send_sms(&self) -> BoxFuture<'_, CliResult<SmsChallenge>> {
        Box::pin(run_net_call(
            self.timeout,
            "发送短信验证码",
            self.cas.send_sms(),
        ))
    }

    fn verify_sms<'a>(&'a self, code: &'a str) -> BoxFuture<'a, CliResult<()>> {
        Box::pin(run_net_call(
            self.timeout,
            "校验短信验证码",
            self.cas.verify_sms(code),
        ))
    }

    fn set_device_trust<'a>(
        &'a self,
        device_id: &'a str,
        is_trusted: bool,
    ) -> BoxFuture<'a, CliResult<()>> {
        Box::pin(run_net_call(
            self.timeout,
            "更新设备信任状态",
            self.cas.set_device_trust(device_id, is_trusted),
        ))
    }

    fn devices(&self, page: u32, page_size: Option<u32>) -> BoxFuture<'_, CliResult<DevicePage>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询登录设备列表",
            self.cas.devices(page, page_size),
        ))
    }

    fn user_info(&self) -> BoxFuture<'_, CliResult<PersonalInfo>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询个人身份信息",
            self.cas.user_info(),
        ))
    }

    fn service_sso_url(&self, service: Service) -> BoxFuture<'_, CliResult<String>> {
        Box::pin(run_net_call(
            self.timeout,
            "获取单点登录跳转地址",
            self.cas.service_sso_url(service),
        ))
    }
}

struct NativeEasPort {
    client: UndergradEasClient,
    timeout: Duration,
}

impl EasPort for NativeEasPort {
    fn current_semester(&self) -> CliResult<Semester> {
        self.client
            .current_semester()
            .cloned()
            .map_err(|error| CliError::from_zzu(&error))
    }

    fn semesters(&self) -> BoxFuture<'_, CliResult<Vec<Semester>>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询学期列表",
            self.client.semesters(),
        ))
    }

    fn timetable(
        &self,
        semester_id: Option<i64>,
        options: TimetableOptions,
    ) -> BoxFuture<'_, CliResult<Timetable>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询学期课表",
            self.client.timetable(semester_id, options),
        ))
    }

    fn transcript(&self) -> BoxFuture<'_, CliResult<Transcript>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询成绩单",
            self.client.transcript(),
        ))
    }

    fn exams(&self) -> BoxFuture<'_, CliResult<Vec<Exam>>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询考试安排",
            self.client.exams(),
        ))
    }

    fn program_completion(&self) -> BoxFuture<'_, CliResult<Vec<ProgramCompletion>>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询培养方案完成进度",
            self.client.program_completion(),
        ))
    }

    fn classroom_catalog(&self) -> BoxFuture<'_, CliResult<ClassroomCatalog>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询教室参照目录",
            self.client.classroom_catalog(),
        ))
    }

    fn classroom_occupancies_page<'a>(
        &'a self,
        req: &'a ClassroomPageRequest,
    ) -> BoxFuture<'a, CliResult<ClassroomPage>> {
        Box::pin(run_net_call(
            self.timeout,
            "分页查询教室占用",
            self.client
                .classroom_occupancies_page(&req.query, req.page, req.page_size),
        ))
    }

    fn classroom_occupancies<'a>(
        &'a self,
        query: &'a ClassroomQuery,
        options: ClassroomFetchOptions,
    ) -> BoxFuture<'a, CliResult<Vec<ClassroomOccupancy>>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询教室占用列表",
            self.client.classroom_occupancies(query, options),
        ))
    }
}

struct NativeEcardPort {
    client: EcardClient,
    timeout: Duration,
}

impl EcardPort for NativeEcardPort {
    fn default_room(&self) -> BoxFuture<'_, CliResult<RoomId>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询默认宿舍房间",
            self.client.default_room(),
        ))
    }

    fn balance(&self) -> BoxFuture<'_, CliResult<Decimal>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询校园卡余额",
            self.client.balance(),
        ))
    }

    fn transactions<'a>(
        &'a self,
        req: &'a TransactionsRequest,
    ) -> BoxFuture<'a, CliResult<Vec<Transaction>>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询校园卡账单流水",
            self.client
                .transactions(&req.query, req.page, req.page_size),
        ))
    }

    fn locations<'a>(
        &'a self,
        parent: &'a str,
    ) -> BoxFuture<'a, CliResult<BTreeMap<String, String>>> {
        Box::pin(run_net_call(
            self.timeout,
            "检索电控位置目录",
            self.client.locations(parent),
        ))
    }

    fn energy_account<'a>(
        &'a self,
        room: Option<&'a RoomId>,
    ) -> BoxFuture<'a, CliResult<EnergyAccount>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询宿舍电控账户",
            self.client.energy_account(room),
        ))
    }

    fn recharge_energy<'a>(
        &'a mut self,
        req: &'a EnergyPaymentRequest,
    ) -> BoxFuture<'a, CliResult<()>> {
        Box::pin(run_net_call(
            self.timeout,
            "电费扣款请求",
            self.client.recharge_energy(
                req.payment_password.expose_secret(),
                req.amount,
                &req.room,
            ),
        ))
    }

    fn recharge_config(&self) -> BoxFuture<'_, CliResult<RechargeConfig>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询校园卡充值配置",
            self.client.recharge_config(),
        ))
    }

    fn create_recharge_order(
        &mut self,
        amount: Decimal,
    ) -> BoxFuture<'_, CliResult<RechargeOrder>> {
        Box::pin(run_net_call(
            self.timeout,
            "创建校园卡充值订单",
            self.client.create_recharge_order(amount),
        ))
    }

    fn payment_channels<'a>(
        &'a self,
        order: &'a RechargeOrder,
    ) -> BoxFuture<'a, CliResult<Vec<PaymentChannel>>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询收银台支付渠道",
            self.client.payment_channels(order),
        ))
    }
}

struct NativeMailPort {
    client: MailClient,
    timeout: Duration,
}

impl MailPort for NativeMailPort {
    fn webmail_url(&self) -> BoxFuture<'_, CliResult<String>> {
        Box::pin(run_net_call(
            self.timeout,
            "获取网页版邮箱入口",
            self.client.webmail_url(),
        ))
    }

    fn unread_count(&self) -> BoxFuture<'_, CliResult<u32>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询收件箱未读邮件数",
            self.client.unread_count(),
        ))
    }

    fn messages(
        &self,
        page: u32,
        page_size: Option<u32>,
    ) -> BoxFuture<'_, CliResult<MailMessagePage>> {
        Box::pin(run_net_call(
            self.timeout,
            "查询收件箱邮件摘要",
            self.client.messages(page, page_size),
        ))
    }
}

#[derive(Debug)]
struct NativeNetPort {
    timeout: Duration,
}

impl NativeNetPort {
    async fn with_self_service<T>(
        &self,
        auth: &SelfServiceAuth,
        action: impl AsyncFnOnce(&mut SelfServiceClient) -> CliResult<T>,
    ) -> CliResult<T> {
        let mut client =
            SelfServiceClient::new(&auth.base_url).map_err(|error| CliError::from_zzu(&error))?;
        run_net_call(
            self.timeout,
            "登录校园网自助服务",
            client.login(&auth.account, auth.password.expose_secret()),
        )
        .await?;
        let result = action(&mut client).await;
        let _ = timeout(Duration::from_secs(2), client.logout()).await;
        result
    }
}

impl NetPort for NativeNetPort {
    fn resolve_ipv4<'a>(&'a self, host: &'a str, port: u16) -> BoxFuture<'a, CliResult<Ipv4Addr>> {
        Box::pin(async move {
            if let Ok(ip) = host.parse::<Ipv4Addr>() {
                return Ok(ip);
            }
            let lookup = tokio::net::lookup_host((host, port));
            let mut addrs = timeout(self.timeout, lookup)
                .await
                .map_err(|_| {
                    CliError::timeout(format!(
                        "解析主机 {host} 的 IPv4 地址超时（超过 {} ms）",
                        self.timeout.as_millis()
                    ))
                })?
                .map_err(|error| {
                    CliError::new(
                        ErrorCode::Connection,
                        format!("无法解析主机 {host}：{error}"),
                        "请检查本地 DNS 与校园网连通性。",
                    )
                    .with_retryable(true)
                })?;
            addrs
                .find_map(|addr| match addr.ip() {
                    IpAddr::V4(v4) => Some(v4),
                    IpAddr::V6(_) => None,
                })
                .ok_or_else(|| {
                    CliError::new(
                        ErrorCode::Connection,
                        format!("主机 {host} 未返回可用的 IPv4 地址"),
                        "请检查本地网络配置与校园网自助服务地址设置。",
                    )
                    .with_retryable(true)
                })
        })
    }

    fn local_ip(&self, target: IpAddr) -> CliResult<IpAddr> {
        local_ip(target).map_err(|error| {
            CliError::new(
                ErrorCode::Connection,
                format!("探测前往 {target} 的本机出口 IP 失败：{error}"),
                "请检查本机网卡与路由配置后重试。",
            )
            .with_retryable(true)
        })
    }

    fn self_service_devices<'a>(
        &'a self,
        auth: &'a SelfServiceAuth,
    ) -> BoxFuture<'a, CliResult<Vec<OnlineDevice>>> {
        Box::pin(self.with_self_service(auth, async |client| {
            run_net_call(self.timeout, "查询校园网在线设备", client.online_devices()).await
        }))
    }

    fn self_service_kick<'a>(
        &'a self,
        auth: &'a SelfServiceAuth,
        session_id: &'a str,
    ) -> BoxFuture<'a, CliResult<()>> {
        Box::pin(self.with_self_service(auth, async |client| {
            run_net_call(
                self.timeout,
                "强制下线校园网终端",
                client.kick_device(session_id),
            )
            .await
        }))
    }
}

impl CampusBackend for NativeZzuBackend {
    fn create_auth(&self, spec: &AuthClientSpec) -> CliResult<Box<dyn AuthPort>> {
        let cas = CasClient::new(
            spec.account.clone(),
            spec.password.expose_secret().to_owned(),
            spec.device_id.clone(),
        )
        .map_err(|error| CliError::from_zzu(&error))?;
        Ok(Box::new(NativeAuthPort {
            cas,
            timeout: self.timeout,
        }))
    }

    fn net(&self) -> &dyn NetPort {
        &self.net
    }
}

// ---------------------------------------------------------------------------
// 顶层执行上下文 AppContext（会话编排 + 自动续期 + 确认门禁）
// ---------------------------------------------------------------------------

/// 单次 CLI 命令执行的依赖注入上下文。
pub(crate) struct AppContext<'a> {
    /// 解析后的全局命令行标志。
    pub(crate) global: &'a GlobalArgs,
    /// 四级合并后的生效配置。
    pub(crate) config: AppConfig,
    /// 进程或测试注入的环境变量快照（用于无 `unsafe` 测试口令文件与环境变量优先级）。
    pub(crate) env: EnvSnapshot,
    /// 解析后的配置、状态与缓存目录路径。
    pub(crate) paths: AppPaths,
    /// 本地凭据存储。
    pub(crate) vault: VaultStore,
    /// 校园服务聚合后端（生产或测试桩）。
    pub(crate) backend: Box<dyn CampusBackend>,
    /// 双模态输出与终端交互引擎。
    pub(crate) output: OutputEngine<'a>,
    /// 可选确定性 Unix 秒级时钟覆盖（供测试固定当前时间与日期）。
    pub(crate) now_epoch_override: Option<i64>,
}

impl fmt::Debug for AppContext<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AppContext")
            .field("config", &self.config)
            .field("env", &self.env)
            .field("paths", &self.paths)
            .field("vault", &self.vault)
            .field("output", &self.output)
            .field("now_epoch_override", &self.now_epoch_override)
            .finish_non_exhaustive()
    }
}

/// 校园卡多步查询复用同一会话；写操作显式访问端口且只执行一次。
pub(crate) struct ActiveEcardSession {
    pub(crate) account: String,
    pub(crate) port: Box<dyn EcardPort>,
}

async fn read_with_renewal<P: ?Sized, T>(
    port: &mut Box<P>,
    read: impl AsyncFn(&P) -> CliResult<T>,
    renew: impl AsyncFnOnce() -> CliResult<Box<P>>,
) -> CliResult<T> {
    match read(port.as_ref()).await {
        Err(error) if error.code() == ErrorCode::TokenExpired => {
            *port = renew().await?;
            read(port.as_ref()).await
        }
        result => result,
    }
}

impl ActiveEcardSession {
    pub(crate) async fn read<T>(
        &mut self,
        ctx: &mut AppContext<'_>,
        read: impl AsyncFn(&(dyn EcardPort + 'static)) -> CliResult<T>,
    ) -> CliResult<T> {
        read_with_renewal(&mut self.port, read, async || {
            ctx.try_reauthenticate_on_expiry(&self.account)
                .await?
                .open_ecard()
                .await
        })
        .await
    }
}

impl AppContext<'_> {
    /// 返回当前 Unix 秒级时间戳（测试中可通过 `now_epoch_override` 固定时钟）。
    #[must_use]
    pub(crate) fn now_epoch_secs(&self) -> i64 {
        self.now_epoch_override
            .unwrap_or_else(|| Timestamp::now().as_second())
    }

    /// 返回当前 `Asia/Shanghai` 时区下的公历日期。
    #[must_use]
    pub(crate) fn today_shanghai(&self) -> Date {
        epoch_to_shanghai_zoned(self.now_epoch_secs()).map_or_else(
            || {
                let fallback = Timestamp::now();
                TimeZone::get("Asia/Shanghai").map_or_else(
                    |_| Date::constant(2026, 1, 1),
                    |tz| fallback.to_zoned_datetime(tz).date(),
                )
            },
            |zoned| zoned.date(),
        )
    }

    /// 返回按配置合并后的目标账号提示（省略时由保险库默认账号决定）。
    #[must_use]
    pub(crate) fn requested_account(&self) -> Option<&str> {
        self.config.account.as_deref()
    }

    /// 加载本地账号数据。
    ///
    /// # Errors
    ///
    /// 凭据读取失败时返回凭据错误。
    pub(crate) fn load_vault(&self) -> CliResult<VaultPayload> {
        self.vault.load()
    }

    /// 按非交互优先级读取 CAS 密码：`--password-stdin` > `ZZU_PASSWORD_FILE`。
    ///
    /// # Errors
    ///
    /// 标准输入或密码文件不可读、为空时返回退出码 `2`。
    pub(crate) fn resolve_cas_password(
        &mut self,
        is_stdin: bool,
    ) -> CliResult<Option<SecretString>> {
        if is_stdin {
            return self.output.read_stdin_secret("CAS 密码").map(Some);
        }
        if let Some(path) = self.env.password_file.as_deref() {
            return read_secret_from_file(path, "CAS 密码").map(Some);
        }
        Ok(None)
    }

    /// 按非交互优先级读取校园网密码：`--password-stdin` > `ZZU_NET_PASSWORD_FILE` > `ZZU_PASSWORD_FILE`。
    ///
    /// # Errors
    ///
    /// 标准输入或密码文件不可读、为空时返回退出码 `2`。
    pub(crate) fn resolve_net_password(
        &mut self,
        is_stdin: bool,
    ) -> CliResult<Option<SecretString>> {
        if is_stdin {
            return self.output.read_stdin_secret("校园网密码").map(Some);
        }
        if let Some(path) = self.env.net_password_file.as_deref() {
            return read_secret_from_file(path, "校园网密码").map(Some);
        }
        if let Some(path) = self.env.password_file.as_deref() {
            return read_secret_from_file(path, "校园网密码").map(Some);
        }
        Ok(None)
    }

    /// 按非交互优先级读取校园卡 6 位支付密码：`--payment-password-stdin` > `ZZU_PAYMENT_PASSWORD_FILE`。
    ///
    /// # Errors
    ///
    /// 标准输入或密码文件不可读、为空时返回退出码 `2`。
    pub(crate) fn resolve_payment_password(
        &mut self,
        is_stdin: bool,
    ) -> CliResult<Option<SecretString>> {
        if is_stdin {
            return self.output.read_stdin_secret("校园卡支付密码").map(Some);
        }
        if let Some(path) = self.env.payment_password_file.as_deref() {
            return read_secret_from_file(path, "校园卡支付密码").map(Some);
        }
        Ok(None)
    }

    /// 执行写操作的非交互 `--yes` 与交互确认检查。
    ///
    /// # Errors
    ///
    /// 非交互环境未传 `--yes`，或交互终端用户拒绝确认时返回退出码 `2`（`confirmation_required`）。
    pub(crate) fn require_confirmation(
        &mut self,
        is_confirmed: bool,
        prompt: &str,
        next_command_hint: &str,
    ) -> CliResult<()> {
        if is_confirmed {
            return Ok(());
        }
        if !self.output.can_prompt() {
            return Err(CliError::confirmation_required(
                format!("非交互模式执行此操作需要 --yes：{prompt}"),
                "已核对操作范围时可直接传入 --yes，否则建议先用 --dry-run 预演。",
            )
            .with_next_commands([next_command_hint]));
        }
        let is_accepted = self.output.prompter().confirm(prompt, false)?;
        if !is_accepted {
            return Err(CliError::confirmation_required(
                "已取消操作",
                "未对远端或本地状态做任何修改。",
            ));
        }
        Ok(())
    }

    /// 获取已通过 15 分钟寿命预检并激活的统一身份认证（CAS）会话。
    ///
    /// 严格执行防互踢状态机：
    /// 1. 令牌剩余有效期大于 900 秒时直接复用本地令牌，不发起密码重登。
    /// 2. 令牌不可复用且关闭自动重登（或未存密码）时，返回退出码 `3`，不调用密码登录。
    /// 3. 令牌不可复用且开启自动重登并存有密码时，静默重登并原子回写新 `Tokens`。
    ///
    /// # Errors
    ///
    /// - 未登录或令牌过期且禁止自动重登时返回退出码 `3`。
    /// - 自动重登触发 MFA 时返回退出码 `4`。
    /// - 网络或加解密异常返回对应退出码。
    pub(crate) async fn ensure_cas_session(&mut self) -> CliResult<(String, Box<dyn AuthPort>)> {
        let payload = self.load_vault()?;
        let requested = self.config.account.clone();
        let record = payload
            .resolve_account(requested.as_deref())
            .cloned()
            .ok_or_else(|| {
                let message = match requested.as_deref() {
                    Some(account) => format!("保险库中未找到账号 {account} 的登录记录"),
                    None => "尚未登录任何校园账号".to_owned(),
                };
                CliError::not_authenticated(message)
            })?;

        let Some(tokens) = record.tokens.clone() else {
            let has_pw = record.cas_password.is_some();
            let next = if has_pw {
                "zzu auth relogin"
            } else {
                "zzu auth login"
            };
            return Err(CliError::not_authenticated(format!(
                "账号 {} 尚未缓存有效登录令牌",
                record.account
            ))
            .with_next_commands([next]));
        };

        let inspection = inspect_tokens(&tokens, self.now_epoch_secs());
        if inspection.is_reusable() {
            let spec = AuthClientSpec {
                account: record.account.clone(),
                password: SecretString::from(String::new()),
                device_id: record.device_id.clone(),
            };
            let auth = self.backend.create_auth(&spec)?;
            auth.set_tokens(tokens).await?;
            auth.login().await?;
            return Ok((record.account, auth));
        }

        if !record.is_auto_relogin_enabled {
            return Err(CliError::token_expired(
                format!(
                    "账号 {} 的令牌已过期或剩余寿命不足 15 分钟，且已关闭自动重登",
                    record.account
                ),
                record.cas_password.is_some(),
            ));
        }

        let Some(password) = record.cas_password.clone() else {
            return Err(CliError::token_expired(
                format!(
                    "账号 {} 的令牌已过期，且保险库未保存 CAS 密码无法自动重登",
                    record.account
                ),
                false,
            ));
        };

        let spec = AuthClientSpec {
            account: record.account.clone(),
            password,
            device_id: record.device_id,
        };
        let auth = self.relogin_and_persist(spec).await?;
        Ok((record.account, auth))
    }

    /// 针对运行期跨越 15 分钟边界导致的 `token_expired`，若账号允许自动重登则强制重登并回写保险库。
    ///
    /// 仅供幂等只读操作调用；非幂等写操作严禁调用本方法自动重试。
    ///
    /// # Errors
    ///
    /// 账号未开启自动重登、无保存密码或重登触发 MFA / 认证失败时返回对应 [`CliError`]。
    async fn try_reauthenticate_on_expiry(
        &mut self,
        account: &str,
    ) -> CliResult<Box<dyn AuthPort>> {
        let payload = self.load_vault()?;
        let record =
            payload.accounts.get(account).cloned().ok_or_else(|| {
                CliError::not_authenticated(format!("保险库中未找到账号 {account}"))
            })?;
        if !record.is_auto_relogin_enabled {
            return Err(CliError::token_expired(
                format!("账号 {account} 令牌已失效，且已关闭自动重登"),
                record.cas_password.is_some(),
            ));
        }
        let Some(password) = record.cas_password.clone() else {
            return Err(CliError::token_expired(
                format!("账号 {account} 令牌已失效，且未保存密码"),
                false,
            ));
        };
        let spec = AuthClientSpec {
            account: account.to_owned(),
            password,
            device_id: record.device_id,
        };
        self.relogin_and_persist(spec).await
    }

    /// 只读操作遇到令牌失效时重建会话，最多重试一次。
    pub(crate) async fn read_cas<T>(
        &mut self,
        read: impl AsyncFn(&(dyn AuthPort + 'static)) -> CliResult<T>,
    ) -> CliResult<T> {
        let (account, mut auth) = self.ensure_cas_session().await?;
        read_with_renewal(&mut auth, read, async || {
            self.try_reauthenticate_on_expiry(&account).await
        })
        .await
    }

    pub(crate) async fn eas_session(&mut self) -> CliResult<Box<dyn EasPort>> {
        self.read_cas(async |auth| auth.open_eas().await).await
    }

    pub(crate) async fn ecard_session(&mut self) -> CliResult<ActiveEcardSession> {
        let (account, mut auth) = self.ensure_cas_session().await?;
        let port = read_with_renewal(
            &mut auth,
            async |auth| auth.open_ecard().await,
            async || self.try_reauthenticate_on_expiry(&account).await,
        )
        .await?;
        Ok(ActiveEcardSession { account, port })
    }

    pub(crate) async fn read_mail<T>(
        &mut self,
        read: impl AsyncFn(&dyn MailPort) -> CliResult<T>,
    ) -> CliResult<T> {
        self.read_cas(async |auth| read(auth.open_mail().await?.as_ref()).await)
            .await
    }

    async fn relogin_and_persist(&mut self, spec: AuthClientSpec) -> CliResult<Box<dyn AuthPort>> {
        let account = spec.account.clone();
        let auth = self.backend.create_auth(&spec)?;
        auth.reauthenticate().await?;
        if let Some(new_tokens) = auth.tokens().await {
            self.vault
                .update(|latest| {
                    let record = latest
                        .accounts
                        .get_mut(&account)
                        .ok_or_else(|| CliError::not_authenticated("重登期间账号已移除"))?;
                    record.tokens = Some(new_tokens);
                    Ok(())
                })
                .map_err(|error| error.after_success("远端重登已完成，会话无法保存"))?;
        }
        Ok(auth)
    }
}

// ---------------------------------------------------------------------------
// 测试专用纯内存 StubBackend 与 TestHarness（供 Phase 1 与 Phase 2 全部子命令复用）
// ---------------------------------------------------------------------------

/// 测试工具模块：提供可灵活预设返回值、注入错误并记录调用历史的纯内存适配器。
#[cfg(test)]
pub(crate) mod test_util {
    use std::{
        collections::VecDeque,
        io::Cursor,
        sync::{Arc, Mutex},
    };

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::{
        cli::OutputFormat,
        output::{NonInteractivePrompter, OutputIo, OutputOptions, Prompter, SharedBuffer},
        vault::AccountRecord,
    };

    /// 生成供单元测试使用的合法格式假 JWT（第二段为 `Base64URL` 编码的 `{"exp": exp_epoch_secs}`）。
    #[must_use]
    pub(crate) fn make_test_jwt(exp_epoch_secs: i64) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(json!({ "exp": exp_epoch_secs }).to_string());
        format!("{header}.{payload}.stub_signature")
    }

    /// 构造有效期为 `now + user_ttl_secs` 与 `now + refresh_ttl_secs` 的测试用 [`Tokens`]。
    #[must_use]
    pub(crate) fn make_test_tokens(
        now_epoch_secs: i64,
        user_ttl_secs: i64,
        refresh_ttl_secs: i64,
    ) -> Tokens {
        Tokens {
            user_token: make_test_jwt(now_epoch_secs + user_ttl_secs),
            refresh_token: make_test_jwt(now_epoch_secs + refresh_ttl_secs),
        }
    }

    /// 构造可通过上游严格校验的测试用 [`RechargeOrder`]，供 `ecard` 与 `schema` 单测复用。
    ///
    /// # Panics
    ///
    /// `order_id` 为空或 `amount == 0` 触发上游校验失败时 panic（仅用于测试）。
    #[must_use]
    pub(crate) fn make_test_recharge_order(
        order_id: &str,
        amount: impl Into<Decimal>,
    ) -> RechargeOrder {
        let amount = amount.into();
        let amount_fen = (amount * Decimal::from(100)).normalize().to_string();
        let raw = json!({
            "id": order_id,
            "amount": amount,
            "payment": {
                "orderInfo": {
                    "partnerid": "zzu-partner",
                    "journo": order_id,
                    "merchantno": "zzu-merchant",
                    "channelno": "103",
                    "txamt": amount_fen,
                    "goodsname": "校园卡充值"
                },
                "callPaywayid": "",
                "callAccountid": "",
                "extend": {
                    "source": "browser",
                    "accessToken": "test-order-payment-secret"
                }
            },
            "checkoutUrl": format!(
                "https://payment.v.zzu.edu.cn/WapCashDesk/e-pay/payways.html?orderInfo=%7B%22journo%22%3A%22{order_id}%22%7D&callAccountid="
            )
        });
        serde_json::from_value(raw).expect("valid test RechargeOrder")
    }

    /// 纯内存后端桩的共享状态与调用记录表。
    #[derive(Default)]
    pub(crate) struct StubState {
        /// 当前模拟会话的令牌队列或默认新签发令牌。
        pub(crate) next_login_tokens: Option<Tokens>,
        /// 令牌返回前模拟其他进程完成的一次本地更新。
        pub(crate) before_tokens: Option<Box<dyn FnOnce() + Send>>,
        /// 按序弹出的 `login` 返回结果（为空时默认成功）。
        pub(crate) login_results: VecDeque<CliResult<()>>,
        /// 按序弹出的 `reauthenticate` 返回结果（为空时默认成功）。
        pub(crate) reauth_results: VecDeque<CliResult<()>>,
        /// `prepare_sms` 预设返回值。
        pub(crate) prepare_sms_result: Option<CliResult<SmsChallenge>>,
        /// 按创建顺序指定认证会话的设备 ID，未指定时使用账号保存的值。
        pub(crate) auth_device_ids: VecDeque<String>,
        /// `devices` 按调用顺序返回的结果。
        pub(crate) devices_results: VecDeque<CliResult<DevicePage>>,
        /// `user_info` 预设返回值。
        pub(crate) user_info_result: Option<CliResult<PersonalInfo>>,
        /// `service_sso_url` 预设返回值。
        pub(crate) service_sso_url_result: Option<CliResult<String>>,

        /// `current_semester` 预设返回值。
        pub(crate) current_semester_result: Option<CliResult<Semester>>,
        /// `semesters` 预设返回值。
        pub(crate) semesters_result: Option<CliResult<Vec<Semester>>>,
        /// `timetable` 预设返回值。
        pub(crate) timetable_result: Option<CliResult<Timetable>>,
        /// `transcript` 预设返回值。
        pub(crate) transcript_result: Option<CliResult<Transcript>>,
        /// `exams` 预设返回值。
        pub(crate) exams_result: Option<CliResult<Vec<Exam>>>,
        /// `program_completion` 预设返回值。
        pub(crate) program_completion_result: Option<CliResult<Vec<ProgramCompletion>>>,
        /// `classroom_catalog` 预设返回值。
        pub(crate) classroom_catalog_result: Option<CliResult<ClassroomCatalog>>,
        /// `classroom_occupancies_page` 预设返回值。
        pub(crate) classroom_page_result: Option<CliResult<ClassroomPage>>,
        /// `classroom_occupancies` 预设返回值。
        pub(crate) classroom_all_result: Option<CliResult<Vec<ClassroomOccupancy>>>,

        /// `default_room` 预设返回值。
        pub(crate) default_room_result: Option<CliResult<RoomId>>,
        /// `balance` 预设返回值。
        pub(crate) balance_result: Option<CliResult<Decimal>>,
        /// `transactions` 预设返回值。
        pub(crate) transactions_result: Option<CliResult<Vec<Transaction>>>,
        /// `locations` 按 `parent` 键映射的预设目录。
        pub(crate) locations_map: BTreeMap<String, CliResult<BTreeMap<String, String>>>,
        /// `energy_account` 预设返回值。
        pub(crate) energy_account_result: Option<CliResult<EnergyAccount>>,
        /// `recharge_energy` 预设返回值。
        pub(crate) recharge_energy_result: Option<CliResult<()>>,
        /// `recharge_config` 预设返回值。
        pub(crate) recharge_config_result: Option<CliResult<RechargeConfig>>,
        /// `create_recharge_order` 预设返回值。
        pub(crate) create_order_result: Option<CliResult<RechargeOrder>>,
        /// `payment_channels` 预设返回值。
        pub(crate) payment_channels_result: Option<CliResult<Vec<PaymentChannel>>>,

        /// `open_mail` 注入失败队列。
        pub(crate) open_mail_errors: VecDeque<CliResult<()>>,
        /// `webmail_url` 预设返回值。
        pub(crate) webmail_url_result: Option<CliResult<String>>,
        /// `unread_count` 预设返回值。
        pub(crate) unread_count_result: Option<CliResult<u32>>,
        /// `messages` 预设返回值。
        pub(crate) mail_messages_result: Option<CliResult<MailMessagePage>>,

        /// `local_ip` 预设返回值。
        pub(crate) local_ip_result: Option<CliResult<IpAddr>>,
        /// `self_service_devices` 预设返回值。
        pub(crate) self_service_devices_result: Option<CliResult<Vec<OnlineDevice>>>,

        // 调用历史观测字段
        /// `login` 总调用次数（含 `set_tokens` 后的令牌复用；仅密码登录计数见 `password_login_calls`）。
        pub(crate) login_calls: usize,
        /// 非空密码（触发网络密码登录或重登）调用次数。
        pub(crate) password_login_calls: usize,
        /// `reauthenticate` 被调用次数。
        pub(crate) reauth_calls: usize,
        /// `set_tokens` 被调用次数。
        pub(crate) set_tokens_calls: usize,
        /// `verify_sms` 收到的验证码记录。
        pub(crate) verified_sms_codes: Vec<String>,
        /// `set_device_trust` 调用记录 `(device_id, is_trusted)`。
        pub(crate) trust_calls: Vec<(String, bool)>,
        /// `devices` 分页调用记录 `(page, page_size)`。
        pub(crate) devices_calls: Vec<(u32, Option<u32>)>,
        /// `service_sso_url` 调用记录。
        pub(crate) sso_calls: Vec<Service>,
        /// `timetable` 调用记录 `(semester_id, options)`。
        pub(crate) timetable_calls: Vec<(Option<i64>, TimetableOptions)>,
        /// `classroom_occupancies_page` 调用记录。
        pub(crate) classroom_page_calls: Vec<ClassroomPageRequest>,
        /// `classroom_occupancies` 全量调用记录。
        pub(crate) classroom_all_calls: Vec<(ClassroomQuery, ClassroomFetchOptions)>,
        /// `transactions` 分页调用记录。
        pub(crate) transactions_calls: Vec<TransactionsRequest>,
        /// `locations` 调用传入的 `parent` 序列。
        pub(crate) locations_calls: Vec<String>,
        /// `recharge_energy` 调用记录 `(room_id, amount)`。
        pub(crate) recharge_calls: Vec<(String, Decimal)>,
        /// `create_recharge_order` 调用记录的充值金额序列。
        pub(crate) created_order_amounts: Vec<Decimal>,
        /// `mail::messages` 分页调用记录 `(page, page_size)`。
        pub(crate) mail_messages_calls: Vec<(u32, Option<u32>)>,
        /// `self_service_kick` 调用记录 `session_id`。
        pub(crate) kick_calls: Vec<String>,
        /// 收到的校园网账号与服务地址，不记录密码。
        pub(crate) net_logins: Vec<(String, String)>,
    }

    /// 跨五大领域的纯内存确定性后端桩。
    #[derive(Clone, Default)]
    pub(crate) struct StubBackend {
        state: Arc<Mutex<StubState>>,
        net: StubNetPort,
    }

    impl StubBackend {
        /// 创建空后端桩。
        #[must_use]
        pub(crate) fn new() -> Self {
            let state = Arc::new(Mutex::new(StubState::default()));
            Self {
                net: StubNetPort {
                    state: Arc::clone(&state),
                },
                state,
            }
        }

        /// 返回内部共享状态互斥锁引用，供测试预设返回值与断言调用记录。
        #[must_use]
        pub(crate) fn state(&self) -> &Arc<Mutex<StubState>> {
            &self.state
        }

        /// 在锁保护下修改或预设测试状态。
        pub(crate) fn configure(&self, f: impl FnOnce(&mut StubState)) {
            if let Ok(mut guard) = self.state.lock() {
                f(&mut guard);
            }
        }
    }

    struct StubAuthPort {
        device_id: String,
        has_password: bool,
        tokens: Mutex<Option<Tokens>>,
        state: Arc<Mutex<StubState>>,
    }

    impl AuthPort for StubAuthPort {
        fn open_eas(&self) -> BoxFuture<'_, CliResult<Box<dyn EasPort>>> {
            Box::pin(async move {
                Ok(Box::new(StubEasPort {
                    state: Arc::clone(&self.state),
                }) as Box<dyn EasPort>)
            })
        }

        fn open_ecard(&self) -> BoxFuture<'_, CliResult<Box<dyn EcardPort>>> {
            Box::pin(async move {
                Ok(Box::new(StubEcardPort {
                    state: Arc::clone(&self.state),
                }) as Box<dyn EcardPort>)
            })
        }

        fn open_mail(&self) -> BoxFuture<'_, CliResult<Box<dyn MailPort>>> {
            Box::pin(async move {
                if let Some(res) = self
                    .state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .open_mail_errors
                    .pop_front()
                {
                    res?;
                }
                Ok(Box::new(StubMailPort {
                    state: Arc::clone(&self.state),
                }) as Box<dyn MailPort>)
            })
        }

        fn device_id(&self) -> &str {
            &self.device_id
        }

        fn set_tokens(&self, tokens: Tokens) -> BoxFuture<'_, CliResult<()>> {
            Box::pin(async move {
                if let Ok(mut guard) = self.state.lock() {
                    guard.set_tokens_calls += 1;
                }
                if let Ok(mut slot) = self.tokens.lock() {
                    *slot = Some(tokens);
                }
                Ok(())
            })
        }

        fn tokens(&self) -> BoxFuture<'_, Option<Tokens>> {
            Box::pin(async move {
                let update = self.state.lock().unwrap().before_tokens.take();
                if let Some(update) = update {
                    update();
                }
                self.tokens.lock().ok().and_then(|guard| guard.clone())
            })
        }

        fn login(&self) -> BoxFuture<'_, CliResult<()>> {
            Box::pin(async move {
                let mut guard = self.state.lock().map_err(|_| {
                    CliError::vault_error("StubState 锁损坏", "请检查单测执行环境。")
                })?;
                guard.login_calls += 1;
                if self.has_password {
                    guard.password_login_calls += 1;
                }
                if let Some(result) = guard.login_results.pop_front() {
                    result?;
                }
                if let Some(new_tokens) = guard.next_login_tokens.clone()
                    && self.has_password
                    && let Ok(mut slot) = self.tokens.lock()
                {
                    *slot = Some(new_tokens);
                }
                Ok(())
            })
        }

        fn reauthenticate(&self) -> BoxFuture<'_, CliResult<()>> {
            Box::pin(async move {
                let mut guard = self.state.lock().map_err(|_| {
                    CliError::vault_error("StubState 锁损坏", "请检查单测执行环境。")
                })?;
                guard.reauth_calls += 1;
                guard.password_login_calls += 1;
                if let Some(result) = guard.reauth_results.pop_front() {
                    result?;
                }
                if let Some(new_tokens) = guard.next_login_tokens.clone()
                    && let Ok(mut slot) = self.tokens.lock()
                {
                    *slot = Some(new_tokens);
                }
                Ok(())
            })
        }

        fn prepare_sms(&self) -> BoxFuture<'_, CliResult<SmsChallenge>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .prepare_sms_result
                    .clone()
                    .unwrap_or_else(|| {
                        Ok(SmsChallenge {
                            secure_phone: Some("138****0000".to_owned()),
                        })
                    })
            })
        }

        fn send_sms(&self) -> BoxFuture<'_, CliResult<SmsChallenge>> {
            Box::pin(async move {
                Ok(SmsChallenge {
                    secure_phone: Some("138****0000".to_owned()),
                })
            })
        }

        fn verify_sms<'a>(&'a self, code: &'a str) -> BoxFuture<'a, CliResult<()>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .verified_sms_codes
                    .push(code.to_owned());
                Ok(())
            })
        }

        fn set_device_trust<'a>(
            &'a self,
            device_id: &'a str,
            is_trusted: bool,
        ) -> BoxFuture<'a, CliResult<()>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .trust_calls
                    .push((device_id.to_owned(), is_trusted));
                Ok(())
            })
        }

        fn devices(
            &self,
            page: u32,
            page_size: Option<u32>,
        ) -> BoxFuture<'_, CliResult<DevicePage>> {
            Box::pin(async move {
                let mut guard = self
                    .state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?;
                guard.devices_calls.push((page, page_size));
                guard
                    .devices_results
                    .pop_front()
                    .unwrap_or_else(|| Err(CliError::not_found("未配置 devices 桩数据", "")))
            })
        }

        fn user_info(&self) -> BoxFuture<'_, CliResult<PersonalInfo>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .user_info_result
                    .clone()
                    .unwrap_or_else(|| Err(CliError::not_found("未配置 user_info 桩数据", "")))
            })
        }

        fn service_sso_url(&self, service: Service) -> BoxFuture<'_, CliResult<String>> {
            Box::pin(async move {
                let mut guard = self
                    .state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?;
                guard.sso_calls.push(service);
                guard.service_sso_url_result.clone().unwrap_or_else(|| {
                    Err(CliError::not_found("未配置 service_sso_url 桩数据", ""))
                })
            })
        }
    }

    struct StubEasPort {
        state: Arc<Mutex<StubState>>,
    }

    impl EasPort for StubEasPort {
        fn current_semester(&self) -> CliResult<Semester> {
            self.state
                .lock()
                .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                .current_semester_result
                .clone()
                .unwrap_or_else(|| Err(CliError::not_found("未配置 current_semester 桩数据", "")))
        }

        fn semesters(&self) -> BoxFuture<'_, CliResult<Vec<Semester>>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .semesters_result
                    .clone()
                    .unwrap_or_else(|| Ok(Vec::new()))
            })
        }

        fn timetable(
            &self,
            semester_id: Option<i64>,
            options: TimetableOptions,
        ) -> BoxFuture<'_, CliResult<Timetable>> {
            Box::pin(async move {
                let mut guard = self
                    .state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?;
                guard.timetable_calls.push((semester_id, options));
                guard
                    .timetable_result
                    .clone()
                    .unwrap_or_else(|| Err(CliError::not_found("未配置 timetable 桩数据", "")))
            })
        }

        fn transcript(&self) -> BoxFuture<'_, CliResult<Transcript>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .transcript_result
                    .clone()
                    .unwrap_or_else(|| Err(CliError::not_found("未配置 transcript 桩数据", "")))
            })
        }

        fn exams(&self) -> BoxFuture<'_, CliResult<Vec<Exam>>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .exams_result
                    .clone()
                    .unwrap_or_else(|| Ok(Vec::new()))
            })
        }

        fn program_completion(&self) -> BoxFuture<'_, CliResult<Vec<ProgramCompletion>>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .program_completion_result
                    .clone()
                    .unwrap_or_else(|| Ok(Vec::new()))
            })
        }

        fn classroom_catalog(&self) -> BoxFuture<'_, CliResult<ClassroomCatalog>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .classroom_catalog_result
                    .clone()
                    .unwrap_or_else(|| {
                        Err(CliError::not_found("未配置 classroom_catalog 桩数据", ""))
                    })
            })
        }

        fn classroom_occupancies_page<'a>(
            &'a self,
            req: &'a ClassroomPageRequest,
        ) -> BoxFuture<'a, CliResult<ClassroomPage>> {
            Box::pin(async move {
                let mut guard = self
                    .state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?;
                guard.classroom_page_calls.push(req.clone());
                guard
                    .classroom_page_result
                    .clone()
                    .unwrap_or_else(|| Err(CliError::not_found("未配置 classroom_page 桩数据", "")))
            })
        }

        fn classroom_occupancies<'a>(
            &'a self,
            query: &'a ClassroomQuery,
            options: ClassroomFetchOptions,
        ) -> BoxFuture<'a, CliResult<Vec<ClassroomOccupancy>>> {
            Box::pin(async move {
                let mut guard = self
                    .state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?;
                guard.classroom_all_calls.push((query.clone(), options));
                guard
                    .classroom_all_result
                    .clone()
                    .unwrap_or_else(|| Ok(Vec::new()))
            })
        }
    }

    struct StubEcardPort {
        state: Arc<Mutex<StubState>>,
    }

    impl EcardPort for StubEcardPort {
        fn default_room(&self) -> BoxFuture<'_, CliResult<RoomId>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .default_room_result
                    .clone()
                    .unwrap_or_else(|| Err(CliError::not_found("未配置 default_room 桩数据", "")))
            })
        }

        fn balance(&self) -> BoxFuture<'_, CliResult<Decimal>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .balance_result
                    .clone()
                    .unwrap_or(Ok(Decimal::ZERO))
            })
        }

        fn transactions<'a>(
            &'a self,
            req: &'a TransactionsRequest,
        ) -> BoxFuture<'a, CliResult<Vec<Transaction>>> {
            Box::pin(async move {
                let mut guard = self
                    .state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?;
                guard.transactions_calls.push(req.clone());
                guard
                    .transactions_result
                    .clone()
                    .unwrap_or_else(|| Ok(Vec::new()))
            })
        }

        fn locations<'a>(
            &'a self,
            parent: &'a str,
        ) -> BoxFuture<'a, CliResult<BTreeMap<String, String>>> {
            Box::pin(async move {
                let mut guard = self
                    .state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?;
                guard.locations_calls.push(parent.to_owned());
                guard
                    .locations_map
                    .get(parent)
                    .cloned()
                    .unwrap_or_else(|| Ok(BTreeMap::new()))
            })
        }

        fn energy_account<'a>(
            &'a self,
            _room: Option<&'a RoomId>,
        ) -> BoxFuture<'a, CliResult<EnergyAccount>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .energy_account_result
                    .clone()
                    .unwrap_or_else(|| Err(CliError::not_found("未配置 energy_account 桩数据", "")))
            })
        }

        fn recharge_energy<'a>(
            &'a mut self,
            req: &'a EnergyPaymentRequest,
        ) -> BoxFuture<'a, CliResult<()>> {
            Box::pin(async move {
                let mut guard = self
                    .state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?;
                guard
                    .recharge_calls
                    .push((req.room.as_ref().to_owned(), req.amount));
                guard.recharge_energy_result.clone().unwrap_or(Ok(()))
            })
        }

        fn recharge_config(&self) -> BoxFuture<'_, CliResult<RechargeConfig>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .recharge_config_result
                    .clone()
                    .unwrap_or_else(|| {
                        Ok(RechargeConfig {
                            amounts: [20, 50, 100].map(Decimal::from).to_vec(),
                            is_browser_payment_enabled: true,
                        })
                    })
            })
        }

        fn create_recharge_order(
            &mut self,
            amount: Decimal,
        ) -> BoxFuture<'_, CliResult<RechargeOrder>> {
            Box::pin(async move {
                let mut guard = self
                    .state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?;
                guard.created_order_amounts.push(amount);
                guard
                    .create_order_result
                    .clone()
                    .unwrap_or_else(|| Err(CliError::not_found("未配置 create_order 桩数据", "")))
            })
        }

        fn payment_channels<'a>(
            &'a self,
            _order: &'a RechargeOrder,
        ) -> BoxFuture<'a, CliResult<Vec<PaymentChannel>>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .payment_channels_result
                    .clone()
                    .unwrap_or_else(|| Ok(Vec::new()))
            })
        }
    }

    struct StubMailPort {
        state: Arc<Mutex<StubState>>,
    }

    impl MailPort for StubMailPort {
        fn webmail_url(&self) -> BoxFuture<'_, CliResult<String>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .webmail_url_result
                    .clone()
                    .unwrap_or_else(|| Err(CliError::not_found("未配置 webmail_url 桩数据", "")))
            })
        }

        fn unread_count(&self) -> BoxFuture<'_, CliResult<u32>> {
            Box::pin(async move {
                self.state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                    .unread_count_result
                    .clone()
                    .unwrap_or(Ok(0))
            })
        }

        fn messages(
            &self,
            page: u32,
            page_size: Option<u32>,
        ) -> BoxFuture<'_, CliResult<MailMessagePage>> {
            Box::pin(async move {
                let mut guard = self
                    .state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?;
                guard.mail_messages_calls.push((page, page_size));
                guard
                    .mail_messages_result
                    .clone()
                    .unwrap_or_else(|| Err(CliError::not_found("未配置 mail_messages 桩数据", "")))
            })
        }
    }

    #[derive(Clone, Default)]
    struct StubNetPort {
        state: Arc<Mutex<StubState>>,
    }

    impl NetPort for StubNetPort {
        fn resolve_ipv4<'a>(
            &'a self,
            host: &'a str,
            _port: u16,
        ) -> BoxFuture<'a, CliResult<Ipv4Addr>> {
            Box::pin(async move {
                Ok(host
                    .parse::<Ipv4Addr>()
                    .unwrap_or(Ipv4Addr::new(10, 2, 7, 16)))
            })
        }

        fn local_ip(&self, _target: IpAddr) -> CliResult<IpAddr> {
            self.state
                .lock()
                .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                .local_ip_result
                .clone()
                .unwrap_or_else(|| Ok(IpAddr::V4(Ipv4Addr::new(10, 171, 51, 216))))
        }

        fn self_service_devices<'a>(
            &'a self,
            auth: &'a SelfServiceAuth,
        ) -> BoxFuture<'a, CliResult<Vec<OnlineDevice>>> {
            Box::pin(async move {
                let mut guard = self.state.lock().expect("stub");
                guard
                    .net_logins
                    .push((auth.account.clone(), auth.base_url.clone()));
                guard
                    .self_service_devices_result
                    .clone()
                    .unwrap_or_else(|| Ok(Vec::new()))
            })
        }

        fn self_service_kick<'a>(
            &'a self,
            auth: &'a SelfServiceAuth,
            session_id: &'a str,
        ) -> BoxFuture<'a, CliResult<()>> {
            Box::pin(async move {
                let mut guard = self
                    .state
                    .lock()
                    .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?;
                guard
                    .net_logins
                    .push((auth.account.clone(), auth.base_url.clone()));
                guard.kick_calls.push(session_id.to_owned());
                Ok(())
            })
        }
    }

    impl CampusBackend for StubBackend {
        fn create_auth(&self, spec: &AuthClientSpec) -> CliResult<Box<dyn AuthPort>> {
            let device_id = self
                .state
                .lock()
                .map_err(|_| CliError::vault_error("StubState 锁损坏", ""))?
                .auth_device_ids
                .pop_front()
                .unwrap_or_else(|| spec.device_id.clone());
            Ok(Box::new(StubAuthPort {
                device_id,
                has_password: !spec.password.expose_secret().is_empty(),
                tokens: Mutex::new(None),
                state: Arc::clone(&self.state),
            }))
        }

        fn net(&self) -> &dyn NetPort {
            &self.net
        }
    }

    /// 端到端命令测试夹具：自动创建隔离临时目录、注入 `stdin`/环境变量并捕获 `stdout`/`stderr`。
    pub(crate) struct TestHarness {
        _temp_dir: TempDir,
        /// 测试用的全局参数实例。
        pub(crate) global: GlobalArgs,
        /// 测试注入的环境变量快照。
        pub(crate) env: EnvSnapshot,
        /// 隔离的目录路径集合。
        pub(crate) paths: AppPaths,
        /// 注入的标准输入字节缓冲。
        pub(crate) stdin_bytes: Vec<u8>,
        /// 捕获的 `stdout` 内存缓冲区。
        pub(crate) stdout: SharedBuffer,
        /// 捕获的 `stderr` 内存缓冲区。
        pub(crate) stderr: SharedBuffer,
        /// 纯内存校园服务后端桩。
        pub(crate) stub: StubBackend,
        /// 模拟标准流是否连接终端。
        is_tty: bool,
        /// 可注入的提示器。
        pub(crate) prompter: Option<Box<dyn Prompter>>,
        /// 固定测试时间戳（默认 `2026-11-27T12:00:00+08:00`）。
        pub(crate) now_epoch_secs: i64,
    }

    impl TestHarness {
        /// 默认测试时钟：`2026-11-27 12:00:00 +08:00`（Unix 秒 `1_795_665_600`）。
        pub(crate) const DEFAULT_NOW_EPOCH: i64 = 1_795_665_600;

        /// 创建使用隔离临时目录与内存桩的非交互 JSON 模式测试夹具。
        ///
        /// # Panics
        ///
        /// 无法创建系统临时目录时触发 panic（仅用于测试）。
        #[must_use]
        pub(crate) fn new() -> Self {
            let temp_dir = TempDir::new().unwrap();
            let paths = AppPaths::from_root(temp_dir.path());
            Self {
                _temp_dir: temp_dir,
                global: GlobalArgs {
                    is_no_color: true,
                    ..Default::default()
                },
                env: EnvSnapshot::default(),
                paths,
                stdin_bytes: Vec::new(),
                stdout: SharedBuffer::new(),
                stderr: SharedBuffer::new(),
                stub: StubBackend::new(),
                is_tty: false,
                prompter: Some(Box::new(NonInteractivePrompter)),
                now_epoch_secs: Self::DEFAULT_NOW_EPOCH,
            }
        }

        /// 注入标准输入字节内容（用于单测 `--password-stdin`、`--payment-password-stdin`、`--input-json -`）。
        #[must_use]
        pub(crate) fn with_stdin(mut self, input: impl Into<Vec<u8>>) -> Self {
            self.stdin_bytes = input.into();
            self
        }

        /// 注入自定义环境变量快照（用于测试口令文件）。
        #[must_use]
        pub(crate) fn with_env(mut self, env: EnvSnapshot) -> Self {
            self.env = env;
            self
        }

        /// 切换输出格式。
        #[must_use]
        pub(crate) fn with_format(mut self, format: OutputFormat) -> Self {
            self.global.format = vec![format];
            self
        }

        /// 设置 `--fields` 裁剪字段列表。
        #[must_use]
        pub(crate) fn with_fields<I, S>(mut self, fields: I) -> Self
        where
            I: IntoIterator<Item = S>,
            S: Into<String>,
        {
            let list: Vec<String> = fields.into_iter().map(Into::into).collect();
            self.global.fields = list;
            self
        }

        /// 设置模拟终端 TTY 状态。
        #[must_use]
        pub(crate) const fn with_tty(mut self, is_tty: bool) -> Self {
            self.is_tty = is_tty;
            self
        }

        /// 注入自定义提示器（如 [`crate::output::ScriptedPrompter`]）。
        #[must_use]
        pub(crate) fn with_prompter(mut self, prompter: Box<dyn Prompter>) -> Self {
            self.prompter = Some(prompter);
            self
        }

        /// 向保险库预置一个带有效可复用令牌的默认测试账号。
        ///
        /// # Panics
        ///
        /// 写入临时目录保险库失败时触发 panic（仅用于测试）。
        #[must_use]
        pub(crate) fn with_logged_in_account(mut self, account: &str) -> Self {
            let mut record = AccountRecord::new(account);
            record.tokens = Some(make_test_tokens(self.now_epoch_secs, 7200, 86400));
            record.cas_password = Some(SecretString::from("test-cas-password"));
            record.is_auto_relogin_enabled = true;
            self = self.with_account_record(record, true);
            self
        }

        /// 向保险库写入自定义 [`AccountRecord`]。
        ///
        /// # Panics
        ///
        /// 写入临时目录保险库失败时触发 panic（仅用于测试）。
        #[must_use]
        pub(crate) fn with_account_record(self, record: AccountRecord, is_default: bool) -> Self {
            self.vault()
                .update(|payload| {
                    if is_default {
                        payload.default_account = Some(record.account.clone());
                    }
                    payload.accounts.insert(record.account.clone(), record);
                    Ok(())
                })
                .expect("seed account");
            self
        }

        pub(crate) fn vault(&self) -> VaultStore {
            VaultStore::new(self.paths.clone())
        }

        /// 从真实命令行解析到分发，只有远端和标准流由测试适配器替代。
        pub(crate) async fn dispatch_json(
            &mut self,
            command: &str,
        ) -> CliResult<serde_json::Value> {
            let args: Vec<_> = std::iter::once("zzu")
                .chain(command.split_whitespace())
                .map(std::ffi::OsString::from)
                .collect();
            let (cli, path) =
                crate::parse_invocation(&args).unwrap_or_else(|error| panic!("{command}: {error}"));
            self.stdout.clear();
            self.stderr.clear();
            self.global = cli.global;
            crate::cmd::dispatch(&path, &cli.command, &mut self.context()).await?;
            Ok(serde_json::from_slice(&self.stdout.bytes()).expect("JSON output"))
        }

        /// 构建可传入 `cmd::*::run` 的 [`AppContext`]。
        ///
        /// # Panics
        ///
        /// 测试夹具的配置或参数无效时触发 panic。
        pub(crate) fn context(&mut self) -> AppContext<'_> {
            let vault = self.vault();
            let prompter = self
                .prompter
                .take()
                .unwrap_or_else(|| Box::new(NonInteractivePrompter));
            let file = crate::config::load_file_config(&self.paths.config_file()).unwrap();
            let config = crate::config::merge_config(&self.global, &self.env, &file).unwrap();
            let output = OutputEngine::with_io(
                OutputOptions {
                    format: OutputOptions::resolve_format(config.format, self.is_tty),
                    fields: self.global.fields.clone(),
                    is_stdout_tty: self.is_tty,
                    is_stderr_tty: self.is_tty,
                    is_stdin_tty: self.is_tty,
                    is_no_input: config.is_no_input,
                    is_no_color: config.is_no_color,
                    is_ci: config.is_ci,
                },
                OutputIo {
                    stdin: Box::new(Cursor::new(std::mem::take(&mut self.stdin_bytes))),
                    stdout: Box::new(self.stdout.clone()),
                    stderr: Box::new(self.stderr.clone()),
                    prompter,
                },
            );
            AppContext {
                global: &self.global,
                config,
                env: self.env.clone(),
                paths: self.paths.clone(),
                vault,
                backend: Box::new(self.stub.clone()),
                output,
                now_epoch_override: Some(self.now_epoch_secs),
            }
        }
    }

    impl Default for TestHarness {
        fn default() -> Self {
            Self::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{test_util::*, *};
    use crate::vault::AccountRecord;

    #[test]
    fn inspect_tokens_enforces_900_second_margin_precisely() {
        let now = 1_795_665_600;
        let reusable = make_test_tokens(now, 901, 3600);
        assert!(inspect_tokens(&reusable, now).is_reusable());
        assert_eq!(
            inspect_tokens(&reusable, now).token_state(),
            TokenState::Valid
        );

        let boundary = make_test_tokens(now, 900, 3600);
        assert!(!inspect_tokens(&boundary, now).is_reusable());
        assert_eq!(
            inspect_tokens(&boundary, now).token_state(),
            TokenState::ExpiringSoon
        );

        let expired_user = make_test_tokens(now, -10, 3600);
        assert!(!inspect_tokens(&expired_user, now).is_reusable());
        assert_eq!(
            inspect_tokens(&expired_user, now).token_state(),
            TokenState::Expired
        );

        let expired_refresh = make_test_tokens(now, 3600, 0);
        assert!(!inspect_tokens(&expired_refresh, now).is_reusable());
        assert_eq!(
            inspect_tokens(&expired_refresh, now).token_state(),
            TokenState::Expired
        );

        for bad_jwt in ["not-a-jwt", "a.%%%invalid%%%.c", "a.eyJmb28iOjF9.c"] {
            let malformed = Tokens {
                user_token: bad_jwt.to_owned(),
                refresh_token: reusable.refresh_token.clone(),
            };
            let inspection = inspect_tokens(&malformed, now);
            assert!(!inspection.is_reusable());
            assert_eq!(inspection.token_state(), TokenState::Expired);
            assert!(inspection.expires_at().is_none());
        }
    }

    #[tokio::test]
    async fn session_reusable_tokens_perform_zero_password_logins() {
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        let stub = harness.stub.clone();
        let mut ctx = harness.context();

        let (account, _auth) = ctx.ensure_cas_session().await.expect("reusable session");
        assert_eq!(account, "202400000001");

        let state = stub.state().lock().expect("lock stub");
        assert_eq!(state.set_tokens_calls, 1);
        assert_eq!(state.login_calls, 1);
        assert_eq!(
            state.password_login_calls, 0,
            "reusable tokens must never trigger password login"
        );
    }

    #[tokio::test]
    async fn session_expired_with_auto_relogin_disabled_never_calls_password_login() {
        let now = TestHarness::DEFAULT_NOW_EPOCH;
        let mut record = AccountRecord::new("202400000001");
        // 令牌处于 15 分钟边界内（仅剩 600 秒），虽然尚未绝对过期但必须视为不可复用。
        record.tokens = Some(make_test_tokens(now, 600, 86400));
        record.cas_password = Some(SecretString::from("my-secret"));
        record.is_auto_relogin_enabled = false;

        let mut harness = TestHarness::new().with_account_record(record, true);
        let stub = harness.stub.clone();
        let mut ctx = harness.context();

        let err = ctx
            .ensure_cas_session()
            .await
            .err()
            .expect("must fail when auto_relogin is disabled");
        assert_eq!(err.exit_code(), crate::error::EXIT_AUTH_REQUIRED);
        assert_eq!(err.code(), ErrorCode::TokenExpired);
        assert_eq!(err.envelope().next_commands, vec!["zzu auth relogin"]);

        let state = stub.state().lock().expect("lock stub");
        assert_eq!(state.login_calls, 0);
        assert_eq!(state.password_login_calls, 0);
        assert_eq!(state.reauth_calls, 0);
    }

    #[tokio::test]
    async fn session_expired_with_auto_relogin_enabled_reauthenticates_and_persists_new_tokens() {
        let now = TestHarness::DEFAULT_NOW_EPOCH;
        let mut record = AccountRecord::new("202400000001");
        record.tokens = Some(make_test_tokens(now, 300, 86400));
        record.cas_password = Some(SecretString::from("my-secret"));
        record.is_auto_relogin_enabled = true;

        let fresh_tokens = make_test_tokens(now, 7200, 172_800);
        let mut harness = TestHarness::new().with_account_record(record, true);
        let stub = harness.stub.clone();
        stub.configure(|s| {
            s.next_login_tokens = Some(fresh_tokens.clone());
        });
        let mut ctx = harness.context();

        let (account, _auth) = ctx
            .ensure_cas_session()
            .await
            .expect("auto relogin should succeed");
        assert_eq!(account, "202400000001");

        let state = stub.state().lock().expect("lock stub");
        assert_eq!(state.reauth_calls, 1);
        assert_eq!(state.password_login_calls, 1);
        drop(state);

        // 确认新令牌已原子回写至保险库。
        let persisted = ctx.load_vault().expect("reload vault");
        let saved_tokens = persisted.accounts["202400000001"]
            .tokens
            .as_ref()
            .expect("new tokens saved");
        assert_eq!(saved_tokens.user_token, fresh_tokens.user_token);
    }

    #[tokio::test]
    async fn session_auto_relogin_mfa_required_returns_exit_code_4() {
        let now = TestHarness::DEFAULT_NOW_EPOCH;
        let mut record = AccountRecord::new("202400000001");
        record.tokens = Some(make_test_tokens(now, -60, 86400));
        record.cas_password = Some(SecretString::from("my-secret"));
        record.is_auto_relogin_enabled = true;

        let mut harness = TestHarness::new().with_account_record(record, true);
        harness.stub.configure(|s| {
            s.reauth_results
                .push_back(Err(CliError::mfa_required("需要完成短信 MFA 验证")));
        });
        let mut ctx = harness.context();

        let err = ctx
            .ensure_cas_session()
            .await
            .err()
            .expect("mfa must fail with exit code 4");
        assert_eq!(err.exit_code(), crate::error::EXIT_MFA_REQUIRED);
        assert_eq!(err.code(), ErrorCode::MfaRequired);
        assert!(err.is_human_action_required());
    }

    #[test]
    fn password_resolvers_respect_stdin_env_file_and_env_var_precedence() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let cas_file = dir.path().join("cas.pw");
        let net_file = dir.path().join("net.pw");
        let pay_file = dir.path().join("pay.pw");

        std::fs::write(&cas_file, " cas-file-pw \n").expect("write cas pw");
        std::fs::write(&net_file, "net-file-pw\r\n").expect("write net pw");
        std::fs::write(&pay_file, "654321\n").expect("write pay pw");

        let env = EnvSnapshot {
            password_file: Some(cas_file.clone()),
            net_password_file: Some(net_file),
            payment_password_file: Some(pay_file),
            ..EnvSnapshot::default()
        };

        let mut harness = TestHarness::new()
            .with_env(env)
            .with_stdin(b"  stdin-secret  \n");
        let mut ctx = harness.context();

        // stdin 优先级高于文件；且保留首尾合法空格。
        let from_stdin = ctx
            .resolve_cas_password(true)
            .expect("stdin cas pw")
            .expect("some");
        assert_eq!(from_stdin.expose_secret(), "  stdin-secret  ");

        // 未传 stdin 时走各自专属密码文件。
        assert_eq!(
            ctx.resolve_cas_password(false)
                .expect("cas file")
                .expect("some")
                .expose_secret(),
            " cas-file-pw "
        );
        assert_eq!(
            ctx.resolve_net_password(false)
                .expect("net file")
                .expect("some")
                .expose_secret(),
            "net-file-pw"
        );
        assert_eq!(
            ctx.resolve_payment_password(false)
                .expect("pay file")
                .expect("some")
                .expose_secret(),
            "654321"
        );
        ctx.env.net_password_file = None;
        assert_eq!(
            ctx.resolve_net_password(false)
                .expect("net fallback to cas file")
                .expect("some")
                .expose_secret(),
            " cas-file-pw "
        );
    }
}
