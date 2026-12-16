//! 统一身份认证、凭据保险库与单点登录子命令（`zzu auth`）。
//!
//! 覆盖账号登录（含交互短信 MFA 三步验证与设备信任联动）、强制重登、
//! 本地状态检查、个人信息查询、历史设备分页、设备信任管理、单点登录地址查询与登出清理。

#[cfg(test)]
use jiff::ZonedDateTime;
use secrecy::SecretString;
use zzu::auth::{DevicePage, PersonalInfo, Service, Tokens};

use crate::{
    cli::{
        AuthCommand, AuthLoginArgs, AuthLoginOutput, AuthLogoutArgs, AuthLogoutOutput,
        AuthReloginArgs, AuthSsoArgs, AuthStatusOutput, AuthSubcommand, AuthTrustArgs,
        DeviceTrustOutput, PaginationArgs, SsoTarget, TokenState, WebUrlOutput,
    },
    config::update_file_config,
    error::{CliError, CliResult, ErrorCode},
    output::{HumanView, build_web_url_table, format_zoned_min},
    session::{AppContext, AuthClientSpec, AuthPort, inspect_tokens},
    vault::AccountRecord,
};

/// 执行 `zzu auth` 领域子命令。
///
/// 在请求网络、写入文件或更新保险库前检查输出格式与 `--fields`。
///
/// # Errors
///
/// 认证失败、参数缺失、输出格式或字段非法、确认门禁拦截、触发 MFA 或网络超时时返回对应退出码的 [`CliError`]。
pub(crate) async fn run(cmd: &AuthCommand, ctx: &mut AppContext<'_>) -> CliResult<()> {
    match &cmd.subcommand {
        AuthSubcommand::Login(args) => run_login(args, ctx).await,
        AuthSubcommand::Relogin(args) => run_relogin(args, ctx).await,
        AuthSubcommand::Status => run_status(ctx),
        AuthSubcommand::Whoami => run_whoami(ctx).await,
        AuthSubcommand::Devices(args) => run_devices(args, ctx).await,
        AuthSubcommand::Trust(args) => run_trust(args, ctx).await,
        AuthSubcommand::Sso(args) => run_sso(args, ctx).await,
        AuthSubcommand::Logout(args) => run_logout(args, ctx),
    }
}

async fn run_login(args: &AuthLoginArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    ctx.output.validate_password_stdin(args.is_password_stdin)?;
    let account = resolve_login_account(ctx)?;
    let device_id = ctx.load_vault()?.accounts.get(&account).map_or_else(
        || AccountRecord::new(&account).device_id,
        |record| record.device_id.clone(),
    );
    let cas_password = resolve_login_cas_password(args, ctx)?;
    let spec = AuthClientSpec {
        account: account.clone(),
        password: cas_password.clone(),
        device_id,
    };
    let auth = ctx.backend.create_auth(&spec)?;
    let has_completed_mfa = perform_login_with_mfa(auth.as_ref(), ctx).await?;

    let is_device_trusted = should_trust_device_after_login(args, has_completed_mfa, ctx)?;
    finish_login(
        auth.as_ref(),
        LoginUpdate {
            account,
            is_device_trusted,
            password: PasswordUpdate::Replace((!args.is_no_save_password).then_some(cas_password)),
            auto_relogin: if args.is_no_save_password || args.is_no_auto_relogin {
                Some(false)
            } else {
                args.is_auto_relogin.then_some(true)
            },
            set_default: args.is_set_default,
        },
        ctx,
    )
    .await
}

async fn run_relogin(args: &AuthReloginArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    let payload = ctx.load_vault()?;
    let requested = ctx.config.account.clone();
    let record = payload
        .resolve_account(requested.as_deref())
        .cloned()
        .ok_or_else(|| CliError::not_authenticated("保险库中未找到可重登的账号记录"))?;

    let Some(password) = record.cas_password.clone() else {
        return Err(CliError::not_authenticated(format!(
            "账号 {} 未在保险库中保存 CAS 密码，无法重登",
            record.account
        ))
        .with_next_commands(["zzu auth login"]));
    };

    let spec = AuthClientSpec {
        account: record.account.clone(),
        password,
        device_id: record.device_id.clone(),
    };
    let auth = ctx.backend.create_auth(&spec)?;
    perform_reauth_with_mfa(auth.as_ref(), ctx).await?;

    finish_login(
        auth.as_ref(),
        LoginUpdate {
            account: record.account,
            is_device_trusted: args.is_trust_device,
            password: PasswordUpdate::Keep,
            auto_relogin: (args.is_auto_relogin || args.is_no_auto_relogin)
                .then_some(args.is_auto_relogin),
            set_default: false,
        },
        ctx,
    )
    .await
}

enum PasswordUpdate {
    Keep,
    Replace(Option<SecretString>),
}
struct LoginUpdate {
    account: String,
    is_device_trusted: bool,
    password: PasswordUpdate,
    auto_relogin: Option<bool>,
    set_default: bool,
}

async fn finish_login(
    auth: &dyn AuthPort,
    update: LoginUpdate,
    ctx: &mut AppContext<'_>,
) -> CliResult<()> {
    let tokens = extract_logged_in_tokens(auth).await?;
    let (expires_at, refresh_expires_at) = extract_token_expirations(&tokens, ctx)?;
    let device_id = auth.device_id();
    if update.is_device_trusted {
        auth.set_device_trust(device_id, true).await?;
    }
    let account = &update.account;
    let save_error = |error: CliError| error.after_success("远端登录已完成，会话无法保存");
    let vault = ctx.vault.lock().map_err(save_error)?;
    let output = vault
        .update(|latest| {
            let current = match update.password {
                PasswordUpdate::Keep => latest
                    .accounts
                    .get_mut(account)
                    .ok_or_else(|| CliError::not_authenticated("重登期间账号已移除"))?,
                PasswordUpdate::Replace(password) => {
                    if update.set_default || latest.default_account.is_none() {
                        latest.default_account = Some(account.clone());
                    }
                    let record = latest
                        .accounts
                        .entry(account.clone())
                        .or_insert_with(|| AccountRecord::new(account));
                    device_id.clone_into(&mut record.device_id);
                    record.cas_password = password;
                    record
                }
            };
            current.tokens = Some(tokens);
            if let Some(enabled) = update.auto_relogin {
                current.is_auto_relogin_enabled = enabled;
            }
            Ok(AuthLoginOutput {
                account: account.clone(),
                device_id: device_id.to_owned(),
                expires_at,
                refresh_expires_at,
                is_auto_relogin: current.is_auto_relogin_enabled,
                has_cas_password: current.cas_password.is_some(),
                is_device_trusted: update.is_device_trusted,
            })
        })
        .map_err(save_error)?;
    if update.set_default {
        persist_default_account_in_config(account, ctx).map_err(|error| {
            error.after_success("远端登录已完成，会话已保存，默认账号配置未更新")
        })?;
    }
    drop(vault);
    ctx.output.render(&output, build_login_table)
}

fn run_status(ctx: &mut AppContext<'_>) -> CliResult<()> {
    let payload = ctx.load_vault()?;

    let requested = ctx.config.account.clone();
    let Some(record) = payload.resolve_account(requested.as_deref()) else {
        let missing = AuthStatusOutput {
            is_logged_in: false,
            account: None,
            token_state: TokenState::Missing,
            expires_at: None,
            refresh_expires_at: None,
            is_auto_relogin: false,
            has_cas_password: false,
            has_net_credentials: false,
            has_payment_password: false,
            default_room: None,
        };
        return ctx.output.render(&missing, build_status_table);
    };

    let (token_state, expires_at, refresh_expires_at, is_logged_in) =
        if let Some(tokens) = record.tokens.as_ref() {
            let inspection = inspect_tokens(tokens, ctx.now_epoch_secs());
            (
                inspection.token_state(),
                inspection.expires_at().cloned(),
                inspection.refresh_expires_at().cloned(),
                inspection.is_reusable(),
            )
        } else {
            (TokenState::Missing, None, None, false)
        };

    let output = AuthStatusOutput {
        is_logged_in,
        account: Some(record.account.clone()),
        token_state,
        expires_at,
        refresh_expires_at,
        is_auto_relogin: record.is_auto_relogin_enabled,
        has_cas_password: record.cas_password.is_some(),
        has_net_credentials: record.net_password.is_some() || record.net_account.is_some(),
        has_payment_password: record.payment_password.is_some(),
        default_room: record
            .default_room
            .as_ref()
            .map(|room| room.as_ref().to_owned()),
    };
    ctx.output.render(&output, build_status_table)
}

async fn run_whoami(ctx: &mut AppContext<'_>) -> CliResult<()> {
    let info = ctx.read_cas(async |auth| auth.user_info().await).await?;
    ctx.output.render(&info, build_whoami_table)
}

async fn run_devices(args: &PaginationArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    super::validate_pagination(Some(args.page), args.page_size)?;

    let (page, device_id) = ctx
        .read_cas(async |auth| {
            let page = auth.devices(args.page, args.page_size).await?;
            Ok((page, auth.device_id().to_owned()))
        })
        .await?;
    ctx.output
        .render(&page, |page| build_devices_table(page, &device_id))
}

async fn run_trust(args: &AuthTrustArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    let payload = ctx.load_vault()?;
    let requested = ctx.config.account.clone();
    let record = payload
        .resolve_account(requested.as_deref())
        .ok_or_else(|| CliError::not_authenticated("尚未登录任何校园账号"))?;

    let device_id = args
        .device_id
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_else(|| record.device_id.clone(), str::to_owned);
    if device_id.is_empty() {
        return Err(CliError::invalid_input(
            "目标设备标识不能为空",
            "请传入有效的 --device-id，或先通过 zzu auth devices 查询设备列表。",
        ));
    }

    let target_trusted = !args.is_revoke;
    if args.is_dry_run {
        let preview = DeviceTrustOutput {
            is_dry_run: true,
            device_id,
            is_trusted: target_trusted,
        };
        return ctx.output.render(&preview, build_trust_table);
    }

    let (_account, auth) = ctx.ensure_cas_session().await?;
    auth.set_device_trust(&device_id, target_trusted).await?;

    let output = DeviceTrustOutput {
        is_dry_run: false,
        device_id,
        is_trusted: target_trusted,
    };
    ctx.output.render(&output, build_trust_table)
}

async fn run_sso(args: &AuthSsoArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    let (service, target) = resolve_sso_target(args)?;
    let url = ctx
        .read_cas(async |auth| auth.service_sso_url(service).await)
        .await?;
    ctx.output
        .render(&WebUrlOutput { target, url }, build_web_url_table)
}

fn run_logout(args: &AuthLogoutArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    let account = ctx
        .load_vault()?
        .resolve_account(ctx.requested_account())
        .map(|record| record.account.clone())
        .ok_or_else(|| CliError::not_authenticated("保险库中未找到可登出的账号记录"))?;

    if args.is_dry_run {
        let preview = AuthLogoutOutput {
            is_dry_run: true,
            account,
            has_purged_credentials: args.is_purge,
        };
        return ctx.output.render(&preview, build_logout_table);
    }

    if args.is_purge {
        let prompt = format!("确认登出账号 {account} 并永久删除该账号保存的全部密码与配置？");
        ctx.require_confirmation(
            args.is_confirmed,
            &prompt,
            "zzu auth logout --purge --dry-run",
        )?;
    }
    ctx.vault.update(|payload| {
        if args.is_purge {
            update_file_config(&ctx.paths, |config| {
                if config.default_account.as_ref() == Some(&account) {
                    config.default_account = None;
                }
            })?;
            payload.accounts.remove(&account);
            if payload.default_account.as_ref() == Some(&account) {
                payload.default_account = payload.accounts.keys().next().cloned();
            }
        } else if let Some(record) = payload.accounts.get_mut(&account) {
            record.tokens = None;
        }
        Ok(())
    })?;

    let output = AuthLogoutOutput {
        is_dry_run: false,
        account,
        has_purged_credentials: args.is_purge,
    };
    ctx.output.render(&output, build_logout_table)
}

// ---------------------------------------------------------------------------
// 登录、MFA、参数解析与表格构建辅助函数
// ---------------------------------------------------------------------------

fn resolve_login_account(ctx: &mut AppContext<'_>) -> CliResult<String> {
    let raw = if let Some(account) = ctx.requested_account() {
        account.to_owned()
    } else if ctx.output.can_prompt() {
        ctx.output.prompter().input("请输入学号或工号", None)?
    } else {
        return Err(CliError::missing_required_input(
            "非交互模式登录缺少账号参数",
            "请通过 --account <学号> 或 ZZU_ACCOUNT 环境变量指定账号。",
        )
        .with_next_commands(["zzu auth login --account <学号> --password-stdin"]));
    };

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::invalid_input(
            "登录账号不能为空",
            "请输入有效的学号或工号。",
        ));
    }
    Ok(trimmed.to_owned())
}

fn resolve_login_cas_password(
    args: &AuthLoginArgs,
    ctx: &mut AppContext<'_>,
) -> CliResult<SecretString> {
    if let Some(password) = ctx.resolve_cas_password(args.is_password_stdin)? {
        return Ok(password);
    }
    if ctx.output.can_prompt() {
        return ctx
            .output
            .prompter()
            .password("请输入统一身份认证（CAS）密码");
    }
    Err(CliError::missing_required_input(
        "非交互模式登录缺少 CAS 密码",
        "请通过 --password-stdin 或环境变量 ZZU_PASSWORD_FILE 提供密码。",
    )
    .with_human_action_required(true)
    .with_next_commands(["zzu auth login --account <学号> --password-stdin"]))
}

async fn perform_login_with_mfa(auth: &dyn AuthPort, ctx: &mut AppContext<'_>) -> CliResult<bool> {
    match auth.login().await {
        Ok(()) => Ok(false),
        Err(error) if error.code() == ErrorCode::MfaRequired => {
            complete_sms_mfa_and_login(auth, error, ctx).await?;
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

async fn perform_reauth_with_mfa(auth: &dyn AuthPort, ctx: &mut AppContext<'_>) -> CliResult<bool> {
    match auth.reauthenticate().await {
        Ok(()) => Ok(false),
        Err(error) if error.code() == ErrorCode::MfaRequired => {
            complete_sms_mfa_and_login(auth, error, ctx).await?;
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

async fn complete_sms_mfa_and_login(
    auth: &dyn AuthPort,
    mfa_error: CliError,
    ctx: &mut AppContext<'_>,
) -> CliResult<()> {
    if !ctx.output.can_prompt() {
        return Err(mfa_error);
    }
    let challenge = auth.prepare_sms().await?;
    let phone_display = challenge
        .secure_phone
        .as_deref()
        .unwrap_or("已绑定安全手机");
    let _ = auth.send_sms().await?;
    ctx.output
        .notice(&format!("已向 {phone_display} 发送短信验证码"));

    let prompt = format!("请输入发送至 {phone_display} 的短信验证码");
    let raw_code = ctx
        .output
        .prompter()
        .input(&prompt, Some("6 位数字验证码"))?;
    let code = raw_code.trim();
    if code.is_empty() {
        return Err(CliError::invalid_input(
            "短信验证码不能为空",
            "请重新执行登录并输入收到的短信验证码。",
        ));
    }
    auth.verify_sms(code).await?;
    auth.login().await
}

async fn extract_logged_in_tokens(auth: &dyn AuthPort) -> CliResult<Tokens> {
    auth.tokens().await.ok_or_else(|| {
        CliError::new(
            ErrorCode::Decode,
            "登录完成但未获取到有效令牌对",
            "请重试 zzu auth login。",
        )
    })
}

fn extract_token_expirations(
    tokens: &Tokens,
    ctx: &AppContext<'_>,
) -> CliResult<(jiff::ZonedDateTime, jiff::ZonedDateTime)> {
    let inspection = inspect_tokens(tokens, ctx.now_epoch_secs());
    let (Some(expires_at), Some(refresh_expires_at)) = (
        inspection.expires_at().cloned(),
        inspection.refresh_expires_at().cloned(),
    ) else {
        return Err(CliError::new(
            ErrorCode::Decode,
            "无法解析服务端签发令牌的过期时间",
            "请重新执行 zzu auth login 获取新令牌。",
        ));
    };
    Ok((expires_at, refresh_expires_at))
}

fn should_trust_device_after_login(
    args: &AuthLoginArgs,
    has_completed_mfa: bool,
    ctx: &mut AppContext<'_>,
) -> CliResult<bool> {
    if args.is_trust_device {
        return Ok(true);
    }
    if args.is_no_trust_device {
        return Ok(false);
    }
    if has_completed_mfa && ctx.output.can_prompt() {
        return ctx
            .output
            .prompter()
            .confirm("是否将当前设备设为免 MFA 受信任设备？", true);
    }
    Ok(false)
}

fn persist_default_account_in_config(account: &str, ctx: &AppContext<'_>) -> CliResult<()> {
    update_file_config(&ctx.paths, |config| {
        config.default_account = Some(account.to_owned());
    })
}

fn resolve_sso_target(args: &AuthSsoArgs) -> CliResult<(Service, String)> {
    match args.service {
        SsoTarget::Email => Ok((Service::Email, "email".to_owned())),
        SsoTarget::Library => Ok((Service::Library, "library".to_owned())),
        SsoTarget::LibraryReservation => Ok((
            Service::LibraryReservation,
            "library_reservation".to_owned(),
        )),
        SsoTarget::Leave => Ok((Service::Leave, "leave".to_owned())),
        SsoTarget::PresidentMailbox => {
            Ok((Service::PresidentMailbox, "president_mailbox".to_owned()))
        }
        SsoTarget::Ecard => Ok((Service::Ecard, "ecard".to_owned())),
        SsoTarget::SportsVenueReservation => Ok((
            Service::SportsVenueReservation,
            "sports_venue_reservation".to_owned(),
        )),
        SsoTarget::DigitalLogistics => {
            Ok((Service::DigitalLogistics, "digital_logistics".to_owned()))
        }
        SsoTarget::OnlineServiceHall => {
            Ok((Service::OnlineServiceHall, "online_service_hall".to_owned()))
        }
        SsoTarget::Eas => {
            let Some(app) = args.eas_app else {
                return Err(CliError::missing_required_input(
                    "单点登录本科教务系统（eas）时必须通过 --eas-app 指定子应用",
                    "请附加 --eas-app（如 timetable、grades、exams、available_classrooms）。",
                )
                .with_next_commands(["zzu auth sso eas --eas-app timetable"]));
            };
            let value =
                clap::ValueEnum::to_possible_value(&app).expect("all EAS targets are CLI values");
            let slug = value.get_name();
            Ok((Service::UndergradEas(app.to_zzu()), format!("eas:{slug}")))
        }
    }
}

const fn format_bool_zh(value: bool) -> &'static str {
    if value { "是" } else { "否" }
}

const fn format_token_state_zh(state: TokenState) -> &'static str {
    match state {
        TokenState::Valid => "有效",
        TokenState::ExpiringSoon => "即将过期（不足 15 分钟）",
        TokenState::Expired => "已过期",
        TokenState::Missing => "未登录",
    }
}

fn format_device_type(raw: Option<&str>) -> &str {
    let Some(trimmed) = raw.map(str::trim).filter(|text| !text.is_empty()) else {
        return "-";
    };
    if trimmed.eq_ignore_ascii_case("PC") {
        "桌面端"
    } else if trimmed.eq_ignore_ascii_case("MOBILE") {
        "移动端"
    } else if trimmed.eq_ignore_ascii_case("OTHER") {
        "其他"
    } else if trimmed.eq_ignore_ascii_case("UNKNOWN") {
        "未知"
    } else {
        trimmed
    }
}

fn build_login_table(data: &AuthLoginOutput) -> HumanView {
    let expires_at = format_zoned_min(&data.expires_at);
    let refresh_expires_at = format_zoned_min(&data.refresh_expires_at);
    HumanView::detail()
        .with_preferred_columns([0])
        .with_row(["账号", data.account.as_str()])
        .with_row(["设备标识", data.device_id.as_str()])
        .with_row(["令牌过期时间", expires_at.as_str()])
        .with_row(["刷新令牌过期时间", refresh_expires_at.as_str()])
        .with_row([
            "CAS 密码",
            if data.has_cas_password {
                "已保存"
            } else {
                "未保存"
            },
        ])
        .with_row(["自动重登", format_bool_zh(data.is_auto_relogin)])
        .with_row(["已信任设备", format_bool_zh(data.is_device_trusted)])
}

fn build_status_table(data: &AuthStatusOutput) -> HumanView {
    let expires_at = data
        .expires_at
        .as_ref()
        .map_or_else(|| "-".to_owned(), format_zoned_min);
    let refresh_expires_at = data
        .refresh_expires_at
        .as_ref()
        .map_or_else(|| "-".to_owned(), format_zoned_min);
    let default_room = data
        .default_room
        .as_deref()
        .map(str::trim)
        .filter(|room| !room.is_empty())
        .unwrap_or("未覆盖（默认跟随一卡通绑定）");
    HumanView::detail()
        .with_preferred_columns([0])
        .with_row(["已登录", format_bool_zh(data.is_logged_in)])
        .with_row(["账号", data.account.as_deref().unwrap_or("未配置")])
        .with_row(["令牌状态", format_token_state_zh(data.token_state)])
        .with_row(["过期时间", expires_at.as_str()])
        .with_row(["刷新令牌过期", refresh_expires_at.as_str()])
        .with_row(["自动重登", format_bool_zh(data.is_auto_relogin)])
        .with_row(["已存 CAS 密码", format_bool_zh(data.has_cas_password)])
        .with_row(["已存校园网凭据", format_bool_zh(data.has_net_credentials)])
        .with_row(["已存支付密码", format_bool_zh(data.has_payment_password)])
        .with_row(["本地默认房间", default_room])
}

fn build_whoami_table(info: &PersonalInfo) -> HumanView {
    HumanView::detail()
        .with_row(["学号/工号", &info.uid])
        .with_row(["姓名", &info.name])
        .with_row(["身份类别", &info.identity_type_name])
        .with_row(["身份编码", &info.identity_type_id])
        .with_row(["所属院系", &info.organization_name])
        .with_row(["院系编码", &info.organization_id])
}

fn build_devices_table(page: &DevicePage, current_device_id: &str) -> HumanView {
    let mut table = HumanView::new([
        "设备标识",
        "受信任",
        "设备类型",
        "操作系统",
        "登录次数",
        "最近登录时间",
        "当前设备",
    ])
    .align_right([4])
    .with_preferred_columns([6, 0, 1, 2, 4, 5])
    .with_footer(format!(
        "第 {}/{} 页（共 {} 条记录）",
        page.page, page.total_pages, page.total_items
    ))
    .with_empty_message("当前没有历史登录设备记录");
    for item in &page.items {
        let device_id = item
            .device_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let os = item
            .os
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("-");
        table.push_row([
            device_id.unwrap_or("（网页登录）").to_owned(),
            format_bool_zh(item.is_trusted).to_owned(),
            format_device_type(item.device_type.as_deref()).to_owned(),
            os.to_owned(),
            item.used_count.to_string(),
            item.last_used_time
                .as_ref()
                .map_or_else(|| "-".to_owned(), format_zoned_min),
            format_bool_zh(device_id == Some(current_device_id)).to_owned(),
        ]);
    }
    table
}

fn build_trust_table(data: &DeviceTrustOutput) -> HumanView {
    let action = if data.is_trusted {
        "信任"
    } else {
        "取消信任"
    };
    let mode = if data.is_dry_run {
        "预演"
    } else {
        "已生效"
    };
    HumanView::receipt(
        format!("{mode}  {action}设备 {}", data.device_id),
        [data.device_id.clone(), action.into(), mode.into()],
    )
}

fn build_logout_table(data: &AuthLogoutOutput) -> HumanView {
    let mode = if data.is_dry_run {
        "预演"
    } else {
        "已完成"
    };
    let action = if data.has_purged_credentials {
        "登出并清除凭据"
    } else {
        "登出"
    };
    HumanView::receipt(
        format!("{mode}  {action}  {}", data.account),
        [data.account.clone(), action.into(), mode.into()],
    )
}

#[cfg(test)]
pub(super) mod tests {
    pub(in crate::cmd) fn seed_contract(harness: &TestHarness) {
        use crate::session::test_util::make_test_tokens;
        harness.stub.configure(|state| {
            state.next_login_tokens = Some(make_test_tokens(
                TestHarness::DEFAULT_NOW_EPOCH,
                7200,
                86400,
            ));
            state.user_info_result = Some(Ok(zzu::auth::PersonalInfo {
                uid: "202400000001".into(),
                name: "张三".into(),
                identity_type_name: "本科生".into(),
                identity_type_id: "1".into(),
                organization_name: "计算机学院".into(),
                organization_id: "1001".into(),
            }));
            state.devices_results.push_back(Ok(zzu::auth::DevicePage {
                items: vec![
                    make_test_device("1", Some("device"), Some("PC")),
                    make_test_device("2", None, None),
                ],
                page: 1,
                page_size: 20,
                total_items: 2,
                total_pages: 1,
            }));
            state.service_sso_url_result = Some(Ok("https://example.org/".into()));
        });
    }
    use crate::{cli::OutputFormat, config::load_file_config};
    use zzu::auth::LoginDevice;
    use zzu::auth::{SmsChallenge, UndergradEasService};

    use super::*;
    use crate::{
        error::{EXIT_AUTH_REQUIRED, EXIT_INVALID_INPUT, EXIT_MFA_REQUIRED},
        output::ScriptedPrompter,
        session::test_util::{TestHarness, make_test_tokens},
    };

    #[tokio::test]
    async fn login_preserves_intervening_vault_updates() {
        for command in ["auth login --password-stdin", "auth relogin", "auth whoami"] {
            let mut harness = TestHarness::new()
                .with_logged_in_account("A")
                .with_stdin(b"example\n");
            seed_contract(&harness);
            let store = harness.vault();
            if command == "auth whoami" {
                store
                    .update(|payload| {
                        payload.accounts.get_mut("A").unwrap().tokens =
                            Some(make_test_tokens(TestHarness::DEFAULT_NOW_EPOCH, 60, 86400));
                        Ok(())
                    })
                    .unwrap();
            }
            harness.stub.configure(|state| {
                state.before_tokens = Some(Box::new(move || {
                    store
                        .update(|payload| {
                            payload.accounts.insert("B".into(), AccountRecord::new("B"));
                            payload.default_account = Some("B".into());
                            payload.accounts.get_mut("A").unwrap().net_account =
                                Some("campus".into());
                            Ok(())
                        })
                        .unwrap();
                }));
            });
            harness
                .dispatch_json(&format!("-a A {command}"))
                .await
                .unwrap();
            let saved = harness.vault().load().unwrap();
            assert_eq!(saved.default_account.as_deref(), Some("B"), "{command}");
            assert!(saved.accounts.contains_key("B"));
            assert_eq!(saved.accounts["A"].net_account.as_deref(), Some("campus"));
            assert!(saved.accounts["A"].tokens.is_some());
        }
    }

    #[tokio::test]
    async fn login_with_interactive_sms_mfa_and_device_trust_persists_vault_without_leaking_jwt() {
        let now = TestHarness::DEFAULT_NOW_EPOCH;
        let fresh_tokens = make_test_tokens(now, 7200, 172_800);
        let jwt_secret_marker = fresh_tokens.user_token.clone();

        let prompter = ScriptedPrompter::new()
            .with_input("202400000001")
            .with_password("my-cas-pass")
            .with_input("886644")
            .with_confirm(true);

        let mut harness = TestHarness::new()
            .with_tty(true)
            .with_format(OutputFormat::Json)
            .with_prompter(Box::new(prompter));
        let stub = harness.stub.clone();
        let stdout_buf = harness.stdout.clone();
        stub.configure(|s| {
            s.login_results
                .push_back(Err(CliError::mfa_required("需要短信 MFA 验证")));
            s.login_results.push_back(Ok(()));
            s.prepare_sms_result = Ok(SmsChallenge {
                secure_phone: Some("139****8888".to_owned()),
            })
            .into();
            s.next_login_tokens = Some(fresh_tokens);
        });

        let mut ctx = harness.context();
        let cmd = AuthCommand {
            subcommand: AuthSubcommand::Login(AuthLoginArgs {
                is_set_default: true,
                ..AuthLoginArgs::default()
            }),
        };
        run(&cmd, &mut ctx)
            .await
            .expect("interactive MFA login succeeds");

        let stdout = stdout_buf.text();
        assert!(
            !stdout.contains(&jwt_secret_marker),
            "stdout must never leak JWT"
        );
        assert!(
            !stdout.contains("my-cas-pass"),
            "stdout must never leak password"
        );

        let parsed: AuthLoginOutput =
            serde_json::from_str(stdout.trim()).expect("valid AuthLoginOutput JSON");
        assert_eq!(parsed.account, "202400000001");
        assert!(parsed.is_auto_relogin);
        assert!(parsed.is_device_trusted);

        let state = stub.state().lock().expect("lock stub");
        assert_eq!(state.verified_sms_codes, vec!["886644"]);
        assert_eq!(state.trust_calls.len(), 1);
        assert!(state.trust_calls[0].1);
        drop(state);

        let file_cfg = load_file_config(&ctx.paths.config_file()).expect("load saved config.toml");
        assert_eq!(file_cfg.default_account.as_deref(), Some("202400000001"));
    }

    #[tokio::test]
    async fn failed_default_save_preserves_remote_login_receipt() {
        let mut harness = TestHarness::new().with_stdin(b"test-password\n");
        harness.global.account = Some("202400000001".to_owned());
        harness.stub.configure(|state| {
            state.next_login_tokens = Some(make_test_tokens(
                TestHarness::DEFAULT_NOW_EPOCH,
                7200,
                86400,
            ));
        });
        let mut ctx = harness.context();
        std::fs::create_dir_all(ctx.paths.config_file()).unwrap();
        let error = run_login(
            &AuthLoginArgs {
                is_password_stdin: true,
                is_set_default: true,
                ..Default::default()
            },
            &mut ctx,
        )
        .await
        .unwrap_err();
        assert!(error.message().contains("远端登录已完成"));
        assert!(!error.is_retryable());
        assert!(
            ctx.load_vault().unwrap().accounts["202400000001"]
                .tokens
                .is_some()
        );
    }

    #[tokio::test]
    async fn login_non_tty_missing_account_or_password_or_mfa_fails_fast() {
        // 缺少账号 -> 退出码 2
        let mut h1 = TestHarness::new();
        let mut ctx1 = h1.context();
        let err_account = run(
            &AuthCommand {
                subcommand: AuthSubcommand::Login(AuthLoginArgs::default()),
            },
            &mut ctx1,
        )
        .await
        .expect_err("missing account must fail");
        assert_eq!(err_account.exit_code(), EXIT_INVALID_INPUT);
        assert_eq!(err_account.code(), ErrorCode::MissingRequiredInput);

        // 有账号但缺密码 -> 退出码 2
        let mut h2 = TestHarness::new();
        h2.global.account = Some("202400000001".to_owned());
        let mut ctx2 = h2.context();
        let err_pw = run(
            &AuthCommand {
                subcommand: AuthSubcommand::Login(AuthLoginArgs::default()),
            },
            &mut ctx2,
        )
        .await
        .expect_err("missing password must fail");
        assert_eq!(err_pw.exit_code(), EXIT_INVALID_INPUT);
        assert_eq!(err_pw.code(), ErrorCode::MissingRequiredInput);
        assert!(err_pw.is_human_action_required());

        // 非交互遇 MFA -> 退出码 4
        let mut h3 = TestHarness::new().with_stdin(b"cas-pass\n");
        h3.global.account = Some("202400000001".to_owned());
        h3.stub.configure(|s| {
            s.login_results
                .push_back(Err(CliError::mfa_required("需要短信验证码")));
        });
        let mut ctx3 = h3.context();
        let err_mfa = run(
            &AuthCommand {
                subcommand: AuthSubcommand::Login(AuthLoginArgs {
                    is_password_stdin: true,
                    ..AuthLoginArgs::default()
                }),
            },
            &mut ctx3,
        )
        .await
        .expect_err("non-tty MFA must fail with code 4");
        assert_eq!(err_mfa.exit_code(), EXIT_MFA_REQUIRED);
        assert_eq!(err_mfa.code(), ErrorCode::MfaRequired);
    }

    #[tokio::test]
    async fn status_shows_raw_account_hides_jwt() {
        let mut harness = TestHarness::new().with_stdin(b"cas-pass\n");
        harness.global.account = Some("202400000001".to_owned());
        let fresh = make_test_tokens(TestHarness::DEFAULT_NOW_EPOCH, 7200, 86400);
        let jwt_raw = fresh.user_token.clone();
        harness.stub.configure(|s| {
            s.next_login_tokens = Some(fresh);
        });
        let stdout_buf = harness.stdout.clone();
        let mut ctx = harness.context();

        run(
            &AuthCommand {
                subcommand: AuthSubcommand::Login(AuthLoginArgs {
                    is_password_stdin: true,
                    ..AuthLoginArgs::default()
                }),
            },
            &mut ctx,
        )
        .await
        .expect("login");

        stdout_buf.clear();
        run(
            &AuthCommand {
                subcommand: AuthSubcommand::Status,
            },
            &mut ctx,
        )
        .await
        .expect("status succeeds");
        let status_raw = stdout_buf.text();
        assert!(!status_raw.contains(&jwt_raw), "status must never leak JWT");
        assert!(
            !status_raw.contains("cas-pass"),
            "status must never leak password"
        );
        let status: AuthStatusOutput =
            serde_json::from_str(status_raw.trim()).expect("AuthStatusOutput");
        assert!(status.is_logged_in);
        assert_eq!(status.account.as_deref(), Some("202400000001"));
        assert_eq!(status.token_state, TokenState::Valid);
        assert!(status.has_cas_password);
    }

    #[tokio::test]
    async fn sso_requires_eas_app_and_returns_the_full_url_only_on_stdout() {
        let secret_url = "https://jwxt.zzu.edu.cn/eams-student-course-table-app/index.html?idToken=SUPER_SECRET_ID_TOKEN";
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        let stub = harness.stub.clone();
        let stdout_buf = harness.stdout.clone();
        let stderr_buf = harness.stderr.clone();
        stub.configure(|s| {
            s.service_sso_url_result = Some(Ok(secret_url.to_owned()));
        });
        let mut ctx = harness.context();

        // 缺少 --eas-app 时发网前立即返回退出码 2。
        let missing_app = run(
            &AuthCommand {
                subcommand: AuthSubcommand::Sso(AuthSsoArgs {
                    service: SsoTarget::Eas,
                    eas_app: None,
                }),
            },
            &mut ctx,
        )
        .await
        .expect_err("eas without --eas-app must fail");
        assert_eq!(missing_app.exit_code(), EXIT_INVALID_INPUT);

        run(
            &AuthCommand {
                subcommand: AuthSubcommand::Sso(AuthSsoArgs {
                    service: SsoTarget::Eas,
                    eas_app: Some(crate::cli::EasAppTarget::Timetable),
                }),
            },
            &mut ctx,
        )
        .await
        .expect("sso succeeds");
        let output: WebUrlOutput = serde_json::from_str(&stdout_buf.text()).expect("web URL");
        assert_eq!(output.target, "eas:timetable");
        assert_eq!(output.url, secret_url);
        assert!(!stderr_buf.text().contains("SUPER_SECRET_ID_TOKEN"));
        assert_eq!(
            stub.state().lock().expect("lock").sso_calls,
            vec![Service::UndergradEas(UndergradEasService::Timetable)]
        );
    }

    #[tokio::test]
    async fn trust_and_revoke_execute_directly_unless_previewed() {
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        let stub = harness.stub.clone();
        let stdout_buf = harness.stdout.clone();
        let mut ctx = harness.context();

        // 正向开启信任幂等，无需 --yes。
        run(
            &AuthCommand {
                subcommand: AuthSubcommand::Trust(AuthTrustArgs {
                    device_id: Some("dev-abc".to_owned()),
                    is_revoke: false,
                    is_dry_run: false,
                }),
            },
            &mut ctx,
        )
        .await
        .expect("positive trust needs no confirmation");
        assert_eq!(
            stub.state().lock().expect("lock").trust_calls,
            vec![("dev-abc".to_owned(), true)]
        );

        run(
            &AuthCommand {
                subcommand: AuthSubcommand::Trust(AuthTrustArgs {
                    device_id: Some("dev-abc".to_owned()),
                    is_revoke: true,
                    is_dry_run: false,
                }),
            },
            &mut ctx,
        )
        .await
        .expect("revoke needs no confirmation");
        assert_eq!(
            stub.state().lock().expect("lock").trust_calls,
            [("dev-abc".to_owned(), true), ("dev-abc".to_owned(), false)]
        );

        // --revoke --dry-run 成功且不发远端请求。
        stdout_buf.clear();
        run(
            &AuthCommand {
                subcommand: AuthSubcommand::Trust(AuthTrustArgs {
                    device_id: Some("dev-abc".to_owned()),
                    is_revoke: true,
                    is_dry_run: true,
                }),
            },
            &mut ctx,
        )
        .await
        .expect("revoke dry-run succeeds");
        let dry_trust: DeviceTrustOutput =
            serde_json::from_str(stdout_buf.text().trim()).expect("DeviceTrustOutput");
        assert!(dry_trust.is_dry_run);
        assert!(!dry_trust.is_trusted);
        assert_eq!(stub.state().lock().expect("lock").trust_calls.len(), 2);
    }

    #[tokio::test]
    async fn only_purge_requires_confirmation_and_removes_configured_default() {
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        let stdout_buf = harness.stdout.clone();
        let mut ctx = harness.context();
        let logout_blocked = run(
            &AuthCommand {
                subcommand: AuthSubcommand::Logout(AuthLogoutArgs {
                    is_purge: true,
                    ..Default::default()
                }),
            },
            &mut ctx,
        )
        .await
        .expect_err("purge without --yes must fail");
        assert_eq!(logout_blocked.exit_code(), EXIT_INVALID_INPUT);
        assert_eq!(logout_blocked.code(), ErrorCode::ConfirmationRequired);

        stdout_buf.clear();
        run(
            &AuthCommand {
                subcommand: AuthSubcommand::Logout(AuthLogoutArgs::default()),
            },
            &mut ctx,
        )
        .await
        .expect("logout needs no confirmation");
        let after_logout = ctx.load_vault().expect("reload vault");
        let rec = &after_logout.accounts["202400000001"];
        assert!(rec.tokens.is_none());
        assert!(rec.cas_password.is_some());

        persist_default_account_in_config("202400000001", &ctx).unwrap();
        // logout --purge --yes 彻底删除账号记录。
        stdout_buf.clear();
        run(
            &AuthCommand {
                subcommand: AuthSubcommand::Logout(AuthLogoutArgs {
                    is_purge: true,
                    is_dry_run: false,
                    is_confirmed: true,
                }),
            },
            &mut ctx,
        )
        .await
        .expect("logout purge succeeds");
        let after_purge = ctx.load_vault().expect("reload vault");
        assert!(after_purge.accounts.is_empty());
        assert_eq!(
            load_file_config(&ctx.paths.config_file())
                .unwrap()
                .default_account,
            None
        );
    }

    #[tokio::test]
    async fn relogin_updates_flags_and_rejects_missing_saved_password() {
        let now = TestHarness::DEFAULT_NOW_EPOCH;
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        let stub = harness.stub.clone();
        let stdout_buf = harness.stdout.clone();
        let new_tokens = make_test_tokens(now, 10_000, 172_800);
        stub.configure(|s| {
            s.next_login_tokens = Some(new_tokens);
        });
        let mut ctx = harness.context();

        run(
            &AuthCommand {
                subcommand: AuthSubcommand::Relogin(AuthReloginArgs {
                    is_auto_relogin: false,
                    is_no_auto_relogin: true,
                    is_trust_device: true,
                }),
            },
            &mut ctx,
        )
        .await
        .expect("relogin succeeds");
        let relogin_out: AuthLoginOutput =
            serde_json::from_str(stdout_buf.text().trim()).expect("AuthLoginOutput");
        assert!(!relogin_out.is_auto_relogin);
        assert!(relogin_out.is_device_trusted);

        // 无保存密码时 relogin 返回退出码 3。
        let mut no_pw_record = AccountRecord::new("202400000002");
        no_pw_record.tokens = Some(make_test_tokens(now, 7200, 86400));
        let mut h_no_pw = TestHarness::new().with_account_record(no_pw_record, true);
        let mut ctx_no_pw = h_no_pw.context();
        let no_pw_err = run(
            &AuthCommand {
                subcommand: AuthSubcommand::Relogin(AuthReloginArgs::default()),
            },
            &mut ctx_no_pw,
        )
        .await
        .expect_err("relogin without saved password must fail");
        assert_eq!(no_pw_err.exit_code(), EXIT_AUTH_REQUIRED);
    }

    #[tokio::test]
    async fn devices_validates_pagination_and_forwards_parameters() {
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        let stub = harness.stub.clone();
        let stdout_buf = harness.stdout.clone();
        let sample_time: ZonedDateTime = "2026-11-26T10:00:00+08:00[Asia/Shanghai]"
            .parse()
            .expect("valid ZonedDateTime");

        stub.configure(|s| {
            s.devices_results.push_back(Ok(DevicePage {
                items: vec![LoginDevice {
                    id: "rec-1".to_owned(),
                    device_id: Some("dev-1".to_owned()),
                    is_trusted: true,
                    device_type: Some("PC".to_owned()),
                    os: Some("MAC_OS_X".to_owned()),
                    browser: None,
                    user_agent: None,
                    used_count: 5,
                    first_used_time: Some(sample_time.clone()),
                    last_used_time: Some(sample_time),
                    previous_used_time: None,
                }],
                page: 2,
                page_size: 10,
                total_items: 15,
                total_pages: 2,
            }));
        });
        let mut ctx = harness.context();

        let bad_page = run(
            &AuthCommand {
                subcommand: AuthSubcommand::Devices(PaginationArgs {
                    page: 0,
                    page_size: None,
                }),
            },
            &mut ctx,
        )
        .await
        .expect_err("page 0 must fail");
        assert_eq!(bad_page.exit_code(), EXIT_INVALID_INPUT);

        run(
            &AuthCommand {
                subcommand: AuthSubcommand::Devices(PaginationArgs {
                    page: 2,
                    page_size: Some(10),
                }),
            },
            &mut ctx,
        )
        .await
        .expect("devices succeeds");
        assert_eq!(
            stub.state().lock().expect("lock").devices_calls,
            vec![(2, Some(10))]
        );
        let devices: DevicePage =
            serde_json::from_str(stdout_buf.text().trim()).expect("DevicePage");
        assert_eq!(devices.items.len(), 1);
        assert_eq!(devices.items[0].device_id.as_deref(), Some("dev-1"));
    }

    #[tokio::test]
    async fn login_without_saving_password_keeps_tokens_and_disables_auto_relogin() {
        let now = TestHarness::DEFAULT_NOW_EPOCH;
        let prompter = ScriptedPrompter::new()
            .with_input("202400000008")
            .with_password("cas-login-pw");

        let mut harness = TestHarness::new()
            .with_tty(true)
            .with_format(OutputFormat::Json)
            .with_prompter(Box::new(prompter));
        let stdout_buf = harness.stdout.clone();
        harness.stub.configure(|s| {
            s.next_login_tokens = Some(make_test_tokens(now, 7200, 86400));
        });
        let mut ctx = harness.context();

        run(
            &AuthCommand {
                subcommand: AuthSubcommand::Login(AuthLoginArgs {
                    is_no_save_password: true,
                    ..Default::default()
                }),
            },
            &mut ctx,
        )
        .await
        .expect("login succeeds");

        let out: AuthLoginOutput =
            serde_json::from_str(stdout_buf.text().trim()).expect("AuthLoginOutput");
        assert!(!out.is_auto_relogin);
        let payload = ctx.load_vault().unwrap();
        let record = &payload.accounts["202400000008"];
        assert!(record.cas_password.is_none());
        assert!(!record.is_auto_relogin_enabled);
        assert!(record.tokens.is_some());
        assert_eq!(record.device_id, out.device_id);
    }

    #[test]
    fn status_and_login_tables_convert_timestamps_to_shanghai_minutes() {
        let utc_expires: ZonedDateTime = "2026-12-27T08:48:41+00:00[UTC]".parse().unwrap();
        let utc_refresh: ZonedDateTime = "2027-01-26T01:05:12+00:00[UTC]".parse().unwrap();

        let status_table = build_status_table(&AuthStatusOutput {
            is_logged_in: true,
            account: Some("202400000001".to_owned()),
            token_state: TokenState::Valid,
            expires_at: Some(utc_expires.clone()),
            refresh_expires_at: Some(utc_refresh.clone()),
            is_auto_relogin: true,
            has_cas_password: true,
            has_net_credentials: false,
            has_payment_password: false,
            default_room: Some("   ".to_owned()),
        });
        assert!(
            status_table
                .rows
                .iter()
                .any(|row| row[0] == "过期时间" && row[1] == "2026-12-27 16:48")
        );
        assert!(status_table.rows.iter().any(|row| {
            row[0] == "本地默认房间" && row[1] == "未覆盖（默认跟随一卡通绑定）"
        }));

        let login_table = build_login_table(&AuthLoginOutput {
            has_cas_password: true,
            account: "202400000001".to_owned(),
            device_id: "dev-1".to_owned(),
            expires_at: utc_expires,
            refresh_expires_at: utc_refresh,
            is_auto_relogin: true,
            is_device_trusted: false,
        });
        assert!(
            login_table
                .rows
                .iter()
                .any(|row| row[0] == "令牌过期时间" && row[1] == "2026-12-27 16:48")
        );
        assert!(
            login_table
                .rows
                .iter()
                .any(|row| row[0] == "刷新令牌过期时间" && row[1] == "2027-01-26 09:05")
        );
    }

    fn make_test_device(
        id: &str,
        device_id: Option<&str>,
        device_type: Option<&str>,
    ) -> LoginDevice {
        LoginDevice {
            id: id.to_owned(),
            device_id: device_id.map(str::to_owned),
            is_trusted: false,
            device_type: device_type.map(str::to_owned),
            os: None,
            browser: None,
            user_agent: None,
            used_count: 1,
            first_used_time: None,
            last_used_time: None,
            previous_used_time: None,
        }
    }

    #[tokio::test]
    async fn devices_plain_appends_current_status_without_decorating_ids() {
        let mut record = AccountRecord::new("202400000001");
        record.device_id = "dev-1".to_owned();
        record.tokens = Some(make_test_tokens(
            TestHarness::DEFAULT_NOW_EPOCH,
            7200,
            86400,
        ));
        let mut harness = TestHarness::new()
            .with_format(OutputFormat::Plain)
            .with_account_record(record, true);
        harness.stub.configure(|state| {
            state.devices_results.push_back(Ok(DevicePage {
                items: vec![
                    make_test_device("other", Some("dev-10"), None),
                    make_test_device("current", Some("  dev-1\t"), None),
                    make_test_device("web", None, None),
                    make_test_device("blank", Some("  "), None),
                ],
                page: 1,
                page_size: 20,
                total_items: 4,
                total_pages: 1,
            }));
        });
        let stdout = harness.stdout.clone();
        let mut ctx = harness.context();
        run_devices(
            &PaginationArgs {
                page: 1,
                page_size: None,
            },
            &mut ctx,
        )
        .await
        .expect("devices TSV");
        assert_eq!(
            stdout.text(),
            concat!(
                "dev-10\t否\t-\t-\t1\t-\t否\n",
                "dev-1\t否\t-\t-\t1\t-\t是\n",
                "（网页登录）\t否\t-\t-\t1\t-\t否\n",
                "（网页登录）\t否\t-\t-\t1\t-\t否\n",
            )
        );
    }

    #[tokio::test]
    async fn devices_markdown_marks_the_refreshed_session_after_expiry() {
        let mut harness = TestHarness::new()
            .with_format(OutputFormat::Md)
            .with_logged_in_account("202400000001");
        harness.stub.configure(|state| {
            state.auth_device_ids = ["old".to_owned(), "new".to_owned()].into();
            state.next_login_tokens = Some(make_test_tokens(
                TestHarness::DEFAULT_NOW_EPOCH,
                7200,
                86400,
            ));
            state
                .devices_results
                .push_back(Err(CliError::token_expired("expired", true)));
            state.devices_results.push_back(Ok(DevicePage {
                items: vec![
                    make_test_device("first", Some("old"), None),
                    make_test_device("second", Some("new"), None),
                ],
                page: 1,
                page_size: 20,
                total_items: 2,
                total_pages: 1,
            }));
        });
        let stdout = harness.stdout.clone();
        let mut ctx = harness.context();
        run_devices(
            &PaginationArgs {
                page: 1,
                page_size: None,
            },
            &mut ctx,
        )
        .await
        .expect("retried devices");
        let rendered = stdout.text();
        assert!(rendered.contains("| 当前设备 |"));
        assert!(rendered.contains("| old | 否 | - | - | 1 | - | 否 |"));
        assert!(rendered.contains("| new | 否 | - | - | 1 | - | 是 |"));
    }

    #[test]
    fn build_devices_table_normalizes_blank_device_ids_and_device_types() {
        let sample_time: ZonedDateTime = "2026-11-26T02:05:44+00:00[UTC]".parse().unwrap();
        let mut mobile = make_test_device("rec-mobile", Some(" dev-mobile "), Some("mobile"));
        mobile.is_trusted = true;
        mobile.os = Some("IOS".to_owned());
        mobile.used_count = 8;
        mobile.last_used_time = Some(sample_time);

        let mut web_other = make_test_device("rec-other", Some("   "), Some("OTHER"));
        web_other.os = Some(" ".to_owned());

        let custom = make_test_device("rec-custom", None, Some("HarmonyOS"));

        let spec = build_devices_table(
            &DevicePage {
                items: vec![mobile, web_other, custom],
                page: 1,
                page_size: 20,
                total_items: 3,
                total_pages: 1,
            },
            "dev-mobile",
        );
        assert_eq!(
            spec.rows[0],
            vec![
                "dev-mobile",
                "是",
                "移动端",
                "IOS",
                "8",
                "2026-11-26 10:05",
                "是"
            ]
        );
        assert_eq!(
            spec.rows[1],
            vec!["（网页登录）", "否", "其他", "-", "1", "-", "否"]
        );
        assert_eq!(
            spec.rows[2],
            vec!["（网页登录）", "否", "HarmonyOS", "-", "1", "-", "否"]
        );
    }
}
