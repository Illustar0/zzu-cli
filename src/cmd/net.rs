//! 校园网自助服务在线终端管理子命令（`zzu net`）。
//!
//! 覆盖校园网自助服务在线终端列表查看（`devices`）与强制踢下线（`kick`）。
//! 校园网子命令使用独立的校园网账密体系，不依赖统一身份认证（CAS）会话。

use std::net::{IpAddr, Ipv4Addr};

use secrecy::SecretString;
use url::{Host, Url};
use zzu::network::OnlineDevice;

use crate::{
    cli::{NetCommand, NetKickArgs, NetKickOutput, NetSelfServiceArgs, NetSubcommand},
    config::AppConfig,
    error::{CliError, CliResult},
    output::{HumanView, format_zoned_min},
    session::{AppContext, NetPort, SelfServiceAuth},
    vault::AccountRecord,
};

enum NetPasswordCommand<'a> {
    Devices,
    Kick { session_id: &'a str },
}

struct NetPasswordRequest<'a> {
    is_password_stdin: bool,
    identity: &'a NetIdentity,
    command: NetPasswordCommand<'a>,
}

/// 执行 `zzu net` 领域子命令。
///
/// # Errors
///
/// 输出格式或字段裁剪无效、参数缺失、目标会话不存在、确认门禁拦截或网络异常时返回对应退出码的 [`CliError`]。
pub(crate) async fn run(cmd: &NetCommand, ctx: &mut AppContext<'_>) -> CliResult<()> {
    match &cmd.subcommand {
        NetSubcommand::Devices(args) => run_devices(args, ctx).await,
        NetSubcommand::Kick(args) => run_kick(args, ctx).await,
    }
}

async fn run_devices(args: &NetSelfServiceArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    ctx.output.validate_password_stdin(args.is_password_stdin)?;
    let base_url = resolve_self_service_url(args.self_service_url.as_deref(), &ctx.config)?;
    let identity = resolve_net_account(args.net_account.as_deref(), ctx)?;
    let password = resolve_net_password(
        &NetPasswordRequest {
            is_password_stdin: args.is_password_stdin,
            identity: &identity,
            command: NetPasswordCommand::Devices,
        },
        ctx,
    )?;

    let auth = SelfServiceAuth {
        base_url,
        account: identity.account.clone(),
        password: password.clone(),
    };
    let devices = ctx.backend.net().self_service_devices(&auth).await?;
    if args.is_save_credentials {
        save_net_credentials(&identity, &password, ctx)?;
    }
    ctx.output
        .render(&devices, |items| build_devices_table(items))
}

async fn run_kick(args: &NetKickArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    ctx.output.validate_password_stdin(args.is_password_stdin)?;
    let session_id = args.session_id.trim();
    if session_id.is_empty() {
        return Err(CliError::invalid_input(
            "在线终端会话 ID（--session-id）不能为空",
            "请先执行 zzu net devices 查询当前在线终端的 sessionId。",
        )
        .with_next_commands(["zzu net devices"]));
    }

    let base_url = resolve_self_service_url(args.self_service_url.as_deref(), &ctx.config)?;
    let identity = resolve_net_account(args.net_account.as_deref(), ctx)?;
    let password = resolve_net_password(
        &NetPasswordRequest {
            is_password_stdin: args.is_password_stdin,
            identity: &identity,
            command: NetPasswordCommand::Kick { session_id },
        },
        ctx,
    )?;
    let auth = SelfServiceAuth {
        base_url: base_url.clone(),
        account: identity.account.clone(),
        password: password.clone(),
    };

    let devices = ctx.backend.net().self_service_devices(&auth).await?;
    let Some(device) = devices.iter().find(|item| item.session_id == session_id) else {
        return Err(CliError::not_found(
            format!("未找到在线终端会话 {session_id}"),
            "请先执行 zzu net devices 核对在线终端列表与 sessionId。",
        )
        .with_next_commands(["zzu net devices"]));
    };

    let local_ip = probe_local_ip_best_effort(&base_url, ctx.backend.net()).await;
    let is_current_machine = is_device_current_machine(device, local_ip);

    if args.is_dry_run {
        if is_current_machine {
            ctx.output
                .notice("警告：目标终端 IP 与本机一致，正式踢下线将断开当前主机网络。");
        }
        let output = build_kick_output(device, is_current_machine, true);
        return ctx.output.render(&output, build_kick_table);
    }

    let prompt = build_kick_confirmation_prompt(device, is_current_machine);
    let next_hint = format!("zzu net kick --session-id {} --dry-run", device.session_id);
    ctx.require_confirmation(args.is_confirmed, &prompt, &next_hint)?;

    ctx.backend
        .net()
        .self_service_kick(&auth, session_id)
        .await?;
    if args.is_save_credentials {
        save_net_credentials(&identity, &password, ctx)
            .map_err(|error| error.after_success(format!("终端 {} 已下线", device.ip)))?;
    }

    let output = build_kick_output(device, is_current_machine, false);
    ctx.output.render(&output, build_kick_table)
}

// ---------------------------------------------------------------------------
// 自助服务地址解析、凭据解析与纯辅助函数
// ---------------------------------------------------------------------------

async fn resolve_url_ipv4(url: &Url, net: &dyn NetPort) -> CliResult<Ipv4Addr> {
    match url.host() {
        Some(Host::Ipv4(ip)) => Ok(ip),
        Some(Host::Domain(domain)) => {
            let port = url.port_or_known_default().unwrap_or(80);
            net.resolve_ipv4(domain, port).await
        }
        _ => Err(CliError::invalid_input(
            format!("地址缺少有效的 IPv4 或域名主机：{url}"),
            "请检查 --self-service-url 配置。",
        )),
    }
}

async fn probe_local_ip_for_url(url: &Url, net: &dyn NetPort) -> CliResult<IpAddr> {
    let target_ipv4 = resolve_url_ipv4(url, net).await?;
    net.local_ip(IpAddr::V4(target_ipv4))
}

async fn probe_local_ip_best_effort(raw_url: &str, net: &dyn NetPort) -> Option<IpAddr> {
    let parsed = Url::parse(raw_url).ok()?;
    probe_local_ip_for_url(&parsed, net).await.ok()
}

fn parse_http_url(raw: &str, label: &str) -> CliResult<Url> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|_| {
        CliError::invalid_input(
            format!("{label}格式无效：{trimmed}"),
            "请传入以 http:// 或 https:// 开头的完整地址。",
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none() {
        return Err(CliError::invalid_input(
            format!("{label}必须为包含主机名的 HTTP/HTTPS 地址：{trimmed}"),
            "请传入以 http:// 或 https:// 开头的完整地址。",
        ));
    }
    Ok(parsed)
}

fn resolve_self_service_url(explicit: Option<&str>, config: &AppConfig) -> CliResult<String> {
    let raw = explicit.unwrap_or(config.self_service_url.as_str());
    let parsed = parse_http_url(raw, "校园网自助服务地址")?;
    Ok(parsed.as_str().to_owned())
}

struct NetIdentity {
    account: String,
    key: String,
}

fn resolve_net_account(explicit: Option<&str>, ctx: &mut AppContext<'_>) -> CliResult<NetIdentity> {
    if let Some(raw) = explicit {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(CliError::invalid_input(
                "校园网账号 --net-account 不能为空",
                "请传入有效的学号或校园网宽带账号。",
            ));
        }
        return Ok(NetIdentity {
            account: trimmed.to_owned(),
            key: ctx.global.account.as_deref().unwrap_or(trimmed).to_owned(),
        });
    }

    if ctx.vault.exists() {
        let payload = ctx.load_vault()?;
        if let Some(record) = payload.resolve_account(ctx.requested_account()) {
            if let Some(net_account) = record
                .net_account
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                return Ok(NetIdentity {
                    account: net_account.to_owned(),
                    key: record.account.clone(),
                });
            }
            return Ok(NetIdentity {
                account: record.account.clone(),
                key: record.account.clone(),
            });
        }
    }

    if let Some(configured) = ctx
        .requested_account()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Ok(NetIdentity {
            account: configured.to_owned(),
            key: configured.to_owned(),
        });
    }

    let entered = ctx
        .output
        .prompter()
        .input("请输入校园网账号（学号或宽带账号）", None)?;
    let trimmed = entered.trim();
    if trimmed.is_empty() {
        return Err(CliError::invalid_input(
            "校园网账号不能为空",
            "请通过 --net-account 或 --account 指定有效账号。",
        ));
    }
    Ok(NetIdentity {
        account: trimmed.to_owned(),
        key: trimmed.to_owned(),
    })
}

fn resolve_net_password(
    req: &NetPasswordRequest<'_>,
    ctx: &mut AppContext<'_>,
) -> CliResult<SecretString> {
    if let Some(secret) = ctx.resolve_net_password(req.is_password_stdin)? {
        return Ok(secret);
    }

    if ctx.vault.exists() {
        let payload = ctx.load_vault()?;
        let matched_record = payload.accounts.get(&req.identity.key).filter(|record| {
            record
                .net_account
                .as_deref()
                .unwrap_or(&record.account)
                .trim()
                == req.identity.account
        });
        if let Some(secret) = matched_record.and_then(|record| record.net_password.clone()) {
            return Ok(secret);
        }
    }

    if !ctx.output.can_prompt() {
        return Err(build_missing_net_password_error(&req.command));
    }

    ctx.output.prompter().password("请输入校园网密码")
}

fn build_missing_net_password_error(command: &NetPasswordCommand<'_>) -> CliError {
    let next_commands = match command {
        NetPasswordCommand::Devices => vec![
            "zzu net devices --password-stdin".to_owned(),
            "zzu net devices --save-credentials".to_owned(),
        ],
        NetPasswordCommand::Kick { session_id } => vec![
            format!("zzu net kick --session-id {session_id} --password-stdin"),
            "zzu net devices --save-credentials".to_owned(),
        ],
    };
    CliError::missing_required_input(
        "非交互模式缺少校园网密码",
        "请通过 --password-stdin、环境变量 ZZU_NET_PASSWORD_FILE 或 ZZU_PASSWORD_FILE 提供校园网密码，或在交互终端配合 --save-credentials 保存凭据后重试。",
    )
    .with_human_action_required(true)
    .with_next_commands(next_commands)
}

fn save_net_credentials(
    identity: &NetIdentity,
    password: &SecretString,
    ctx: &AppContext<'_>,
) -> CliResult<()> {
    ctx.vault.update(|payload| {
        let record = payload
            .accounts
            .entry(identity.key.clone())
            .or_insert_with(|| AccountRecord::new(&identity.key));
        record.net_account = Some(identity.account.clone());
        record.net_password = Some(password.clone());
        payload
            .default_account
            .get_or_insert_with(|| identity.key.clone());
        Ok(())
    })
}

fn is_device_current_machine(device: &OnlineDevice, local_ip: Option<IpAddr>) -> bool {
    let Some(local) = local_ip else {
        return false;
    };
    let trimmed = device.ip.trim();
    match trimmed.parse::<IpAddr>() {
        Ok(device_ip) => device_ip == local,
        Err(_) => trimmed == local.to_string(),
    }
}

fn build_kick_output(
    device: &OnlineDevice,
    is_current_machine: bool,
    is_dry_run: bool,
) -> NetKickOutput {
    NetKickOutput {
        is_dry_run,
        is_kicked: !is_dry_run,
        session_id: device.session_id.clone(),
        ip: non_empty_option(&device.ip),
        mac: non_empty_option(&device.mac),
        terminal_type: non_empty_option(&device.terminal_type),
        is_current_machine,
    }
}

fn build_kick_confirmation_prompt(device: &OnlineDevice, is_current_machine: bool) -> String {
    let ip_display = if device.ip.trim().is_empty() {
        "未知 IP"
    } else {
        device.ip.trim()
    };
    let type_display = if device.terminal_type.trim().is_empty() {
        "未知终端"
    } else {
        device.terminal_type.trim()
    };
    let summary = format!(
        "会话 {}（IP 为 {ip_display}，类型为 {type_display}）",
        device.session_id
    );
    if is_current_machine {
        format!(
            "警告：目标终端 {summary} 与当前本机 IP 一致，执行后本机将立即断网，确认强制踢下线？"
        )
    } else {
        format!("确认强制踢下线在线终端 {summary}？")
    }
}

fn non_empty_option(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

// ---------------------------------------------------------------------------
// 人类可读表格渲染器
// ---------------------------------------------------------------------------

fn build_devices_table(devices: &[OnlineDevice]) -> HumanView {
    let mut table = HumanView::new([
        "会话 ID",
        "终端 IP",
        "MAC 地址",
        "设备类型",
        "主机名",
        "登录时间",
        "在线时长",
        "流量（上行 / 下行）",
    ])
    .align_right([6, 7])
    .with_preferred_columns([1, 2, 5, 6])
    .with_empty_message("当前账号暂无在线校园网终端");

    for device in devices {
        let host = if device.host_name.is_empty() {
            "-"
        } else {
            device.host_name.as_str()
        };
        let login_time = format_zoned_min(&device.login_time);
        let traffic = format!("{} / {}", device.up_flow, device.down_flow);
        table.push_row([
            device.session_id.clone(),
            device.ip.clone(),
            device.mac.clone(),
            device.terminal_type.clone(),
            host.to_owned(),
            login_time,
            format_duration_secs(device.use_time),
            traffic,
        ]);
    }
    table
}

fn build_kick_table(output: &NetKickOutput) -> HumanView {
    let mode = if output.is_dry_run {
        "预演（--dry-run）"
    } else {
        "正式执行"
    };
    let status = if output.is_kicked {
        "已强制下线"
    } else {
        "未执行"
    };
    let mut table = HumanView::detail()
        .with_preferred_columns([0])
        .with_row(["运行模式", mode])
        .with_row(["执行结果", status])
        .with_row(["会话 ID", output.session_id.as_str()])
        .with_row([
            "是否当前本机",
            if output.is_current_machine {
                "是（将导致本机断网）"
            } else {
                "否"
            },
        ]);
    if let Some(ip) = output.ip.as_deref() {
        table.push_row(["终端 IP", ip]);
    }
    if let Some(mac) = output.mac.as_deref() {
        table.push_row(["MAC 地址", mac]);
    }
    if let Some(kind) = output.terminal_type.as_deref() {
        table.push_row(["设备类型", kind]);
    }
    table
}

fn format_duration_secs(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    if hours > 0 {
        return format!("{hours} 小时 {minutes} 分");
    }
    if minutes > 0 {
        return format!("{minutes} 分 {secs} 秒");
    }
    format!("{secs} 秒")
}

#[cfg(test)]
pub(super) mod tests {
    pub(in crate::cmd) fn seed_contract(harness: &TestHarness) {
        harness.stub.configure(|state| {
            state.self_service_devices_result = Some(Ok(sample_online_devices()));
        });
    }
    use crate::error::ErrorCode;
    use std::net::{IpAddr, Ipv4Addr};

    use jiff::ZonedDateTime;
    use secrecy::ExposeSecret;

    use super::*;
    use crate::{
        cli::OutputFormat,
        config::EnvSnapshot,
        error::{EXIT_INVALID_INPUT, EXIT_NOT_FOUND},
        output::ScriptedPrompter,
        session::test_util::TestHarness,
    };

    fn sample_online_devices() -> Vec<OnlineDevice> {
        let login_time: ZonedDateTime = "2026-11-27T08:00:00+08:00[Asia/Shanghai]"
            .parse()
            .expect("valid zoned");
        vec![
            OnlineDevice {
                bras_id: "bras-1".to_owned(),
                down_flow: "1.2 GB".to_owned(),
                host_name: "my-laptop".to_owned(),
                ip: "10.171.51.216".to_owned(),
                login_time: login_time.clone(),
                mac: "AA:BB:CC:DD:EE:01".to_owned(),
                session_id: "sess-current".to_owned(),
                terminal_type: "PC".to_owned(),
                up_flow: "256 MB".to_owned(),
                use_time: 5400,
                user_id: 1001,
            },
            OnlineDevice {
                bras_id: "bras-1".to_owned(),
                down_flow: "320 MB".to_owned(),
                host_name: String::new(),
                ip: "10.171.51.220".to_owned(),
                login_time,
                mac: "AA:BB:CC:DD:EE:02".to_owned(),
                session_id: "sess-phone".to_owned(),
                terminal_type: "Mobile".to_owned(),
                up_flow: "48 MB".to_owned(),
                use_time: 1200,
                user_id: 1001,
            },
        ]
    }

    #[tokio::test]
    async fn devices_reads_password_file_and_renders_online_devices() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let pw_file = dir.path().join("net.pw");
        std::fs::write(&pw_file, "self-service-pw\n").expect("write pw file");

        let expected = sample_online_devices();
        let mut harness = TestHarness::new()
            .with_logged_in_account("202400000001")
            .with_env(EnvSnapshot {
                net_password_file: Some(pw_file),
                ..EnvSnapshot::default()
            });
        harness.stub.configure(|state| {
            state.self_service_devices_result = Some(Ok(expected.clone()));
        });
        let stdout = harness.stdout.clone();
        let mut ctx = harness.context();

        let cmd = NetCommand {
            subcommand: NetSubcommand::Devices(NetSelfServiceArgs {
                is_save_credentials: true,
                ..NetSelfServiceArgs::default()
            }),
        };
        run(&cmd, &mut ctx).await.expect("net devices succeeds");

        let parsed: Vec<OnlineDevice> =
            serde_json::from_str(stdout.text().trim()).expect("valid devices json");
        assert_eq!(parsed, expected);

        let reloaded = ctx.load_vault().expect("reload vault");
        assert_eq!(
            reloaded.accounts["202400000001"]
                .net_password
                .as_ref()
                .expect("saved net password")
                .expose_secret(),
            "self-service-pw"
        );
    }

    #[tokio::test]
    async fn kick_unknown_session_returns_exit_code_7() {
        let devices = sample_online_devices();
        let current_ip = IpAddr::V4(Ipv4Addr::new(10, 171, 51, 216));
        let mut harness = TestHarness::new()
            .with_logged_in_account("202400000001")
            .with_stdin(b"self-pw\n");
        harness.stub.configure(|state| {
            state.self_service_devices_result = Some(Ok(devices));
            state.local_ip_result = Some(Ok(current_ip));
        });
        let stub = harness.stub.clone();
        let stdout = harness.stdout.clone();
        let mut ctx = harness.context();

        let cmd = NetCommand {
            subcommand: NetSubcommand::Kick(NetKickArgs {
                session_id: "sess-unknown".to_owned(),
                self_service_url: None,
                net_account: None,
                is_password_stdin: true,
                is_save_credentials: false,
                is_dry_run: false,
                is_confirmed: true,
            }),
        };
        let err = run(&cmd, &mut ctx)
            .await
            .expect_err("unknown session must return not_found");
        assert_eq!(err.exit_code(), EXIT_NOT_FOUND);
        assert_eq!(err.code(), ErrorCode::NotFound);
        assert_eq!(stdout.bytes(), Vec::<u8>::new());
        assert_eq!(
            stub.state().lock().expect("lock stub").kick_calls,
            Vec::<String>::new()
        );
    }

    #[tokio::test]
    async fn kick_current_machine_warns_and_enforces_dry_run_and_yes_gate() {
        let devices = sample_online_devices();
        let current_ip = IpAddr::V4(Ipv4Addr::new(10, 171, 51, 216));

        // 1. 非 TTY 未传 --yes -> 退出码 2 且提示醒目警告本机即将断网。
        let mut warn_harness = TestHarness::new()
            .with_logged_in_account("202400000001")
            .with_stdin(b"self-pw\n");
        warn_harness.stub.configure(|state| {
            state.self_service_devices_result = Some(Ok(devices.clone()));
            state.local_ip_result = Some(Ok(current_ip));
        });
        let warn_stub = warn_harness.stub.clone();
        let mut warn_ctx = warn_harness.context();

        let current_cmd = NetCommand {
            subcommand: NetSubcommand::Kick(NetKickArgs {
                session_id: "sess-current".to_owned(),
                self_service_url: None,
                net_account: None,
                is_password_stdin: true,
                is_save_credentials: false,
                is_dry_run: false,
                is_confirmed: false,
            }),
        };
        let err = run(&current_cmd, &mut warn_ctx)
            .await
            .expect_err("non-tty kick without --yes must fail");
        assert_eq!(err.exit_code(), EXIT_INVALID_INPUT);
        assert_eq!(err.code(), ErrorCode::ConfirmationRequired);
        assert!(err.message().contains("当前本机"));
        assert!(err.message().contains("断网"));
        assert_eq!(
            warn_stub.state().lock().expect("lock stub").kick_calls,
            Vec::<String>::new()
        );

        // 2. --dry-run 标注 isCurrentMachine == true 且不执行踢下线。
        let mut dry_harness = TestHarness::new()
            .with_logged_in_account("202400000001")
            .with_stdin(b"self-pw\n");
        dry_harness.stub.configure(|state| {
            state.self_service_devices_result = Some(Ok(devices));
            state.local_ip_result = Some(Ok(current_ip));
        });
        let dry_stub = dry_harness.stub.clone();
        let dry_stdout = dry_harness.stdout.clone();
        let mut dry_ctx = dry_harness.context();

        let dry_cmd = NetCommand {
            subcommand: NetSubcommand::Kick(NetKickArgs {
                session_id: "sess-current".to_owned(),
                self_service_url: None,
                net_account: None,
                is_password_stdin: true,
                is_save_credentials: false,
                is_dry_run: true,
                is_confirmed: false,
            }),
        };
        run(&dry_cmd, &mut dry_ctx)
            .await
            .expect("kick dry-run succeeds");
        let dry_out: NetKickOutput =
            serde_json::from_str(dry_stdout.text().trim()).expect("valid dry-run kick json");
        assert!(dry_out.is_dry_run);
        assert!(!dry_out.is_kicked);
        assert!(dry_out.is_current_machine);
        assert_eq!(dry_out.ip.as_deref(), Some("10.171.51.216"));
        assert_eq!(
            dry_stub.state().lock().expect("lock stub").kick_calls,
            Vec::<String>::new()
        );
    }

    #[tokio::test]
    async fn kick_confirmed_in_tty_executes_and_outputs_receipt() {
        let devices = sample_online_devices();
        let current_ip = IpAddr::V4(Ipv4Addr::new(10, 171, 51, 216));
        let mut harness = TestHarness::new()
            .with_logged_in_account("202400000001")
            .with_tty(true)
            .with_format(OutputFormat::Json)
            .with_prompter(Box::new(
                ScriptedPrompter::new()
                    .with_password("self-pw")
                    .with_confirm(true),
            ));
        harness.stub.configure(|state| {
            state.self_service_devices_result = Some(Ok(devices));
            state.local_ip_result = Some(Ok(current_ip));
        });
        let stub = harness.stub.clone();
        let stdout = harness.stdout.clone();
        let mut ctx = harness.context();

        let cmd = NetCommand {
            subcommand: NetSubcommand::Kick(NetKickArgs {
                session_id: "sess-phone".to_owned(),
                self_service_url: None,
                net_account: None,
                is_password_stdin: false,
                is_save_credentials: false,
                is_dry_run: false,
                is_confirmed: false,
            }),
        };
        run(&cmd, &mut ctx).await.expect("confirmed kick succeeds");
        let output: NetKickOutput =
            serde_json::from_str(stdout.text().trim()).expect("valid NetKickOutput");
        assert!(!output.is_dry_run);
        assert!(output.is_kicked);
        assert!(!output.is_current_machine);
        assert_eq!(output.session_id, "sess-phone");
        assert_eq!(
            stub.state().lock().expect("lock stub").kick_calls,
            vec!["sess-phone".to_owned()]
        );
    }

    #[tokio::test]
    async fn explicit_net_account_never_borrows_or_replaces_default_credentials() {
        let mut record = AccountRecord::new("A");
        record.net_password = Some(SecretString::from("password-A"));
        let mut harness = TestHarness::new()
            .with_account_record(record, true)
            .with_env(EnvSnapshot {
                account: Some("A".to_owned()),
                ..Default::default()
            });
        let command = "net devices --net-account B --self-service-url https://example.org/Self";
        let error = harness.dispatch_json(command).await.unwrap_err();
        assert_eq!(error.code(), crate::error::ErrorCode::MissingRequiredInput);
        assert_eq!(harness.stub.state().lock().unwrap().net_logins.len(), 0);
        harness = harness.with_stdin(b"password-B\n");
        harness
            .dispatch_json(&format!("{command} --password-stdin --save-credentials"))
            .await
            .unwrap();
        harness.dispatch_json(command).await.unwrap();
        let expected = ("B".to_owned(), "https://example.org/Self".to_owned());
        assert_eq!(
            harness.stub.state().lock().unwrap().net_logins,
            [expected.clone(), expected]
        );
        let saved = harness.vault().load().unwrap();
        assert_eq!(saved.default_account.as_deref(), Some("A"));
        for key in ["A", "B"] {
            assert_eq!(
                saved.accounts[key]
                    .net_password
                    .as_ref()
                    .unwrap()
                    .expose_secret(),
                format!("password-{key}")
            );
        }
    }

    #[tokio::test]
    async fn devices_reuses_vault_net_account_and_password_fallback() {
        let mut record = AccountRecord::new("202400000001");
        record.net_account = Some("broadband_99".to_owned());
        record.net_password = Some(SecretString::from("saved-net-pw"));

        let expected = sample_online_devices();
        let mut harness = TestHarness::new().with_account_record(record, true);
        harness.stub.configure(|state| {
            state.self_service_devices_result = Some(Ok(expected.clone()));
        });
        let stdout = harness.stdout.clone();
        let mut ctx = harness.context();

        let cmd = NetCommand {
            subcommand: NetSubcommand::Devices(NetSelfServiceArgs::default()),
        };
        run(&cmd, &mut ctx)
            .await
            .expect("vault net credentials should be reused for devices");
        let parsed: Vec<OnlineDevice> =
            serde_json::from_str(stdout.text().trim()).expect("valid devices json");
        assert_eq!(parsed, expected);
    }

    #[tokio::test]
    async fn net_validates_urls_and_session_ids_and_preserves_kick_receipt_on_local_save_failure() {
        for bad_url in ["ftp://10.2.7.16/Self", "/Self", "http://"] {
            let mut harness = TestHarness::new()
                .with_logged_in_account("202400000001")
                .with_stdin(b"self-pw\n");
            let mut ctx = harness.context();
            let err = run(
                &NetCommand {
                    subcommand: NetSubcommand::Devices(NetSelfServiceArgs {
                        self_service_url: Some(bad_url.to_owned()),
                        is_password_stdin: true,
                        ..Default::default()
                    }),
                },
                &mut ctx,
            )
            .await
            .expect_err("non-HTTP self-service URL must be rejected");
            assert_eq!(err.exit_code(), EXIT_INVALID_INPUT);
            assert_eq!(err.code(), ErrorCode::InvalidInput);
        }

        let mut blank_session = TestHarness::new()
            .with_logged_in_account("202400000001")
            .with_stdin(b"self-pw\n");
        let mut blank_ctx = blank_session.context();
        let blank_err = run(
            &NetCommand {
                subcommand: NetSubcommand::Kick(NetKickArgs {
                    session_id: "   ".to_owned(),
                    self_service_url: None,
                    net_account: None,
                    is_password_stdin: true,
                    is_save_credentials: false,
                    is_dry_run: false,
                    is_confirmed: true,
                }),
            },
            &mut blank_ctx,
        )
        .await
        .expect_err("blank session_id must fail before network");
        drop(blank_ctx);
        assert_eq!(blank_err.exit_code(), EXIT_INVALID_INPUT);
        assert_eq!(
            blank_session.stub.state().lock().unwrap().net_logins,
            Vec::new()
        );

        // 远端踢下线已成功后若本地保存凭据失败，必须标记为不可重试并在错误消息中保留已下线回执。
        let mut save_fail = TestHarness::new()
            .with_stdin(b"self-pw\n")
            .with_env(EnvSnapshot {
                account: Some("202400000001".to_owned()),
                ..Default::default()
            });
        save_fail.stub.configure(|state| {
            state.self_service_devices_result = Some(Ok(sample_online_devices()));
        });
        let mut ctx = save_fail.context();
        std::fs::create_dir_all(&ctx.paths.config_dir).unwrap();
        std::fs::write(&ctx.paths.state_dir, b"not-a-directory").unwrap();
        let err = run(
            &NetCommand {
                subcommand: NetSubcommand::Kick(NetKickArgs {
                    session_id: "sess-phone".to_owned(),
                    self_service_url: None,
                    net_account: None,
                    is_password_stdin: true,
                    is_save_credentials: true,
                    is_dry_run: false,
                    is_confirmed: true,
                }),
            },
            &mut ctx,
        )
        .await
        .expect_err("vault save failure after kick must report error");
        assert!(!err.is_retryable());
        assert!(err.is_human_action_required());
        assert!(err.message().contains("终端 10.171.51.220 已下线"));
    }
}
