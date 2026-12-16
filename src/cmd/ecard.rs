//! 校园卡与宿舍电控服务子命令（`zzu ecard`）。
//!
//! 本模块编排余额查询、账单流水、电控位置目录、
//! 默认宿舍设置、宿舍电控查询与扣款充值，以及网页收银台充值订单全流程。
//! 严格守卫以下安全红线：
//! - `ecard recharge-energy` 在扣款前强制核对四级中文房间名称、余额充足性与二次确认门禁；
//!   扣款在途遇响应中断、网关未决、超时、解码或加解密异常时一律转为 `payment_outcome_unknown` 且绝不重试。
//! - `ecard order create` 只返回订单摘要，`ecard order open` 返回完整收银台 URL。

#[cfg(test)]
use std::collections::BTreeMap;
#[cfg(test)]
use zzu::ecard::{PaymentChannel, RechargeConfig};

use jiff::{Span, civil::Date};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret, SecretString};
use zzu::ecard::{
    DEFAULT_TRANSACTION_PAGE_SIZE, EnergyAccount, RechargeOrder, RoomId, Transaction,
    TransactionQuery,
};

use crate::{
    cli::{
        CliTransactionKind, DefaultRoomOutput, EcardBalanceOutput, EcardBillsArgs, EcardCommand,
        EcardEnergyArgs, EcardOrderChannelsArgs, EcardOrderCommand, EcardOrderCreateArgs,
        EcardOrderOpenArgs, EcardOrderSubcommand, EcardRechargeEnergyArgs, EcardRoomsArgs,
        EcardSetRoomArgs, EcardSubcommand, EnergyRechargeOutput, LocationItem, OrderCheckoutOutput,
        OrderSummaryOutput, PaymentChannelItem, RechargeConfigOutput,
    },
    error::{CliError, CliResult, ErrorCode},
    output::{HumanView, format_zoned_sec},
    session::{ActiveEcardSession, AppContext, EnergyPaymentRequest, TransactionsRequest},
};

const CURRENCY_CNY: &str = "CNY";
const DEFAULT_BILLS_DAYS: u32 = 7;

/// 执行 `zzu ecard` 领域子命令。
///
/// # Errors
///
/// - 房间号或金额无效、日期范围倒挂、缺参或未确认写操作时返回退出码 `2`。
/// - 未登录或令牌失效且禁止自动重登时返回退出码 `3`；触发 MFA 时返回退出码 `4`。
/// - 本地订单或支付渠道不存在时返回退出码 `7`。
/// - 余额不足、网页充值未开放、扣款在途结果未知或远端业务拒绝时返回退出码 `1`。
/// - 网络连接失败或只读查询超时时返回退出码 `5`。
pub(crate) async fn run(cmd: &EcardCommand, ctx: &mut AppContext<'_>) -> CliResult<()> {
    match &cmd.subcommand {
        EcardSubcommand::Balance => run_balance(ctx).await,
        EcardSubcommand::Bills(args) => run_bills(args, ctx).await,
        EcardSubcommand::Rooms(args) => run_rooms(args, ctx).await,
        EcardSubcommand::SetRoom(args) => run_set_room(args, ctx),
        EcardSubcommand::Energy(args) => run_energy(args, ctx).await,
        EcardSubcommand::RechargeEnergy(args) => run_recharge_energy(args, ctx).await,
        EcardSubcommand::Order(order_cmd) => run_order(order_cmd, ctx).await,
    }
}

// ---------------------------------------------------------------------------
// 余额查询
// ---------------------------------------------------------------------------

async fn run_balance(ctx: &mut AppContext<'_>) -> CliResult<()> {
    let mut session = ctx.ecard_session().await?;
    let balance = session.read(ctx, async |port| port.balance().await).await?;
    let output = EcardBalanceOutput {
        balance,
        currency: CURRENCY_CNY.to_owned(),
    };
    ctx.output.render(&output, |item| {
        HumanView::receipt(
            format!("校园卡余额  {} {}", item.balance, item.currency),
            [item.balance.to_string(), item.currency.clone()],
        )
    })
}

// ---------------------------------------------------------------------------
// 账单流水查询
// ---------------------------------------------------------------------------

async fn run_bills(args: &EcardBillsArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    let today = ctx.today_shanghai();
    let request = build_transactions_request(args, today)?;
    let mut session = ctx.ecard_session().await?;
    let transactions = session
        .read(ctx, async |port| port.transactions(&request).await)
        .await?;
    ctx.output
        .render(&transactions, |items| build_bills_table(items))
}

fn build_transactions_request(
    args: &EcardBillsArgs,
    today: Date,
) -> CliResult<TransactionsRequest> {
    super::validate_pagination(Some(args.page), args.page_size)?;
    let page_size = args.page_size.unwrap_or(DEFAULT_TRANSACTION_PAGE_SIZE);
    let (start_date, end_date) = resolve_bills_date_range(args, today)?;
    let query = TransactionQuery {
        start_date,
        end_date,
        kind: args.kind.map(CliTransactionKind::to_zzu),
    };
    Ok(TransactionsRequest {
        query,
        page: args.page,
        page_size: Some(page_size),
    })
}

fn resolve_bills_date_range(args: &EcardBillsArgs, today: Date) -> CliResult<(Date, Date)> {
    let has_explicit_date = args.start_date.is_some() || args.end_date.is_some();
    if args.is_today && (args.days.is_some() || has_explicit_date) {
        return Err(CliError::invalid_input(
            "--today 不能与 --days、--start-date 或 --end-date 同时使用",
            "请仅保留一种日期筛选方式。",
        ));
    }
    if args.days.is_some() && has_explicit_date {
        return Err(CliError::invalid_input(
            "--days 不能与 --start-date 或 --end-date 同时使用",
            "请改用 --days 指定最近天数，或改用起止日期精确筛选。",
        ));
    }

    if args.is_today {
        return Ok((today, today));
    }

    if has_explicit_date {
        let end_date = args.end_date.unwrap_or(today);
        let start_date = match args.start_date {
            Some(start) => start,
            None => subtract_inclusive_days(end_date, DEFAULT_BILLS_DAYS)?,
        };
        if start_date > end_date {
            return Err(CliError::invalid_input(
                format!("起始日期 {start_date} 不能晚于截止日期 {end_date}"),
                "请调整 --start-date 与 --end-date，确保起始日期早于或等于截止日期。",
            ));
        }
        return Ok((start_date, end_date));
    }

    let days = args.days.unwrap_or(DEFAULT_BILLS_DAYS);
    let start_date = subtract_inclusive_days(today, days)?;
    Ok((start_date, today))
}

fn subtract_inclusive_days(end_date: Date, days: u32) -> CliResult<Date> {
    if days == 0 {
        return Err(CliError::invalid_input(
            "查询天数 --days 必须大于 0",
            "请传入正整数天数（如 --days 7 查询含今日在内的最近 7 天）。",
        ));
    }
    let offset = i64::from(days - 1);
    let span = Span::new().try_days(offset).map_err(|_| {
        CliError::invalid_input(
            format!("查询天数 --days 超出有效日期范围：{days}"),
            "请传入合理的查询天数，或改用 --start-date 与 --end-date。",
        )
    })?;
    end_date.checked_sub(span).map_err(|_| {
        CliError::invalid_input(
            format!("查询天数 --days 超出有效日期范围：{days}"),
            "请传入合理的查询天数，或改用 --start-date 与 --end-date。",
        )
    })
}

fn build_bills_table(transactions: &[Transaction]) -> HumanView {
    let mut table = HumanView::new(["时间", "金额", "商户", "摘要", "状态"])
        .align_right([1])
        .with_preferred_columns([0, 1, 4])
        .with_empty_message("当前日期范围内没有校园卡流水记录");
    for tx in transactions {
        let time_text = format_zoned_sec(&tx.time);
        let amount_text = format!("{} {CURRENCY_CNY}", tx.amount);
        let merchant = if tx.merchant_name.is_empty() {
            "-"
        } else {
            tx.merchant_name.as_str()
        };
        let summary = if tx.summary.is_empty() {
            "-"
        } else {
            tx.summary.as_str()
        };
        let status = if tx.is_refund { "退款" } else { "正常" };
        table.push_row([
            time_text,
            amount_text,
            merchant.to_owned(),
            summary.to_owned(),
            status.to_owned(),
        ]);
    }
    table
}

// ---------------------------------------------------------------------------
// 电控目录检索与默认房间设置
// ---------------------------------------------------------------------------

async fn run_rooms(args: &EcardRoomsArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    let parent = args.parent.trim();
    validate_location_parent(parent)?;
    let mut session = ctx.ecard_session().await?;
    let entries = session
        .read(ctx, async |port| port.locations(parent).await)
        .await?;
    let items: Vec<LocationItem> = entries
        .into_iter()
        .map(|(id, name)| LocationItem {
            id: qualify_location_id(parent, &id),
            name,
        })
        .collect();
    ctx.output
        .render(&items, |rows| build_locations_table(rows))
}

fn qualify_location_id(parent: &str, raw_id: &str) -> String {
    let child = raw_id.trim();
    if parent.is_empty() {
        return child.to_owned();
    }
    if parent.contains("--") {
        if child.contains("--") {
            child.to_owned()
        } else {
            format!("{parent}-{child}")
        }
    } else if parent.contains('-') {
        if child.contains("--") {
            child.to_owned()
        } else {
            format!("{parent}--{child}")
        }
    } else if child.contains('-') {
        child.to_owned()
    } else {
        format!("{parent}-{child}")
    }
}

fn validate_location_parent(parent: &str) -> CliResult<()> {
    if parent.is_empty() {
        return Ok(());
    }
    let invalid = || {
        CliError::invalid_input(
            format!("上级位置编码格式无效：{parent}"),
            "位置编码仅支持空字符串、area、area-building 或 area-building--level。",
        )
        .with_next_commands(["zzu ecard rooms"])
    };
    if parent.chars().any(char::is_whitespace) {
        return Err(invalid());
    }
    if let Some((building_path, level)) = parent.split_once("--") {
        let (area, building) = building_path.split_once('-').ok_or_else(invalid)?;
        if [area, building, level]
            .iter()
            .any(|part| part.is_empty() || part.contains('-'))
        {
            return Err(invalid());
        }
        return Ok(());
    }
    if let Some((area, building)) = parent.split_once('-') {
        if area.is_empty() || building.is_empty() || building.contains('-') {
            return Err(invalid());
        }
        return Ok(());
    }
    Ok(())
}

fn build_locations_table(items: &[LocationItem]) -> HumanView {
    let mut table = HumanView::new(["位置编码", "名称"])
        .with_preferred_columns([0])
        .with_empty_message("当前层级下没有可选电控位置");
    for item in items {
        table.push_row([item.id.as_str(), item.name.as_str()]);
    }
    table
}

fn run_set_room(args: &EcardSetRoomArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    let room = parse_room_id(&args.room)?;
    let requested = ctx.requested_account();
    let account = ctx.vault.update(|payload| {
        let record = payload
            .resolve_account_mut(requested)
            .ok_or_else(|| missing_account_error(requested))?;
        record.default_room = Some(room.clone());
        Ok(record.account.clone())
    })?;

    let output = DefaultRoomOutput {
        account,
        room: room.to_string(),
    };
    ctx.output.render(&output, |item| {
        HumanView::receipt(
            format!("账号 {} 的默认宿舍已设为 {}", item.account, item.room),
            [item.account.clone(), item.room.clone()],
        )
    })
}

fn parse_room_id(raw: &str) -> CliResult<RoomId> {
    let trimmed = raw.trim();
    if trimmed.chars().any(char::is_whitespace) {
        return Err(CliError::invalid_input(
            format!("房间号不能包含空白字符：{raw}"),
            "请传入四段格式 area-building--level-room，或先执行 zzu ecard rooms 逐级查询。",
        )
        .with_next_commands(["zzu ecard rooms"]));
    }
    trimmed.parse::<RoomId>().map_err(|error| {
        CliError::invalid_input(
            format!("房间号格式无效（{raw}）：{}", error.message()),
            "请传入四段格式 area-building--level-room，或先执行 zzu ecard rooms 逐级查询。",
        )
        .with_next_commands(["zzu ecard rooms"])
    })
}

fn missing_account_error(requested: Option<&str>) -> CliError {
    let message = match requested {
        Some(account) => format!("保险库中未找到账号 {account} 的登录记录"),
        None => "尚未登录任何校园账号".to_owned(),
    };
    CliError::not_authenticated(message)
}

// ---------------------------------------------------------------------------
// 宿舍电控查询与电费充值
// ---------------------------------------------------------------------------

async fn run_energy(args: &EcardEnergyArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    let explicit_room = args.room.as_deref().map(parse_room_id).transpose()?;
    let mut session = ctx.ecard_session().await?;
    let target_room = resolve_target_room(explicit_room, &mut session, ctx).await?;
    let energy = session
        .read(ctx, async |port| {
            port.energy_account(Some(&target_room)).await
        })
        .await?;
    ctx.output.render(&energy, build_energy_table)
}

async fn resolve_target_room(
    explicit_room: Option<RoomId>,
    session: &mut ActiveEcardSession,
    ctx: &mut AppContext<'_>,
) -> CliResult<RoomId> {
    if let Some(room) = explicit_room {
        return Ok(room);
    }
    let payload = ctx.load_vault()?;
    if let Some(local_room) = payload
        .accounts
        .get(&session.account)
        .and_then(|record| record.default_room.clone())
    {
        return Ok(local_room);
    }
    session
        .read(ctx, async |port| port.default_room().await)
        .await
}

fn build_energy_table(info: &EnergyAccount) -> HumanView {
    let unit_price = info.unit_price.map_or_else(
        || "-".to_owned(),
        |price| format!("{price} {CURRENCY_CNY}/kWh"),
    );
    let electricity_balance = info
        .electricity_balance
        .map_or_else(|| "-".to_owned(), |bal| format!("{bal} {CURRENCY_CNY}"));
    let card_balance = info
        .card_balance
        .map_or_else(|| "-".to_owned(), |bal| format!("{bal} {CURRENCY_CNY}"));

    HumanView::detail()
        .with_row(["房间号", info.room.as_ref()])
        .with_row(["房间名称", info.room_name.as_deref().unwrap_or("-")])
        .with_row(["剩余电量", &format!("{} kWh", info.remaining_energy)])
        .with_row(["电价单价", &unit_price])
        .with_row(["电费余额", &electricity_balance])
        .with_row(["校园卡余额", &card_balance])
        .with_row(["电表状态", info.status.as_deref().unwrap_or("-")])
}

struct RechargeTarget {
    room: RoomId,
    amount: Decimal,
}

struct EnergyPreflight {
    room: RoomId,
    room_name: Option<String>,
    amount: Decimal,
    remaining_energy_before: f64,
    card_balance_before: Decimal,
    estimated_balance_after: Decimal,
    is_balance_sufficient: bool,
}

fn validate_recharge_amount(amount: Decimal) -> CliResult<()> {
    if amount <= Decimal::ZERO || amount.normalize().scale() > 2 {
        return Err(CliError::invalid_input(
            "充值金额必须大于 0 元且精确到分",
            "请通过 --amount 传入正数，最多保留两位有效小数，例如 10.50。",
        ));
    }
    Ok(())
}

async fn run_recharge_energy(
    args: &EcardRechargeEnergyArgs,
    ctx: &mut AppContext<'_>,
) -> CliResult<()> {
    ctx.output
        .validate_password_stdin(args.is_payment_password_stdin)?;
    validate_recharge_amount(args.amount)?;
    let explicit_room = args.room.as_deref().map(parse_room_id).transpose()?;
    let mut session = ctx.ecard_session().await?;
    let target_room = resolve_target_room(explicit_room, &mut session, ctx).await?;
    let target = RechargeTarget {
        room: target_room,
        amount: args.amount,
    };
    let preflight = preflight_energy_recharge(target, &mut session, ctx).await?;

    if args.is_dry_run {
        let output = preflight.into_output(true);
        return ctx.output.render(&output, build_energy_recharge_table);
    }

    if !preflight.is_balance_sufficient {
        let amount_decimal = preflight.amount;
        return Err(CliError::new(
            ErrorCode::Remote,
            format!(
                "校园卡余额不足：当前余额 {} {CURRENCY_CNY}，待充值金额 {amount_decimal} {CURRENCY_CNY}",
                preflight.card_balance_before
            ),
            "请先通过 zzu ecard order create 为校园卡充值，或调小 --amount 充值金额。",
        )
        .with_next_commands(["zzu ecard balance", "zzu ecard order config"]));
    }

    // 正式扣款门禁：先完成 --yes / TTY 二次确认，再读取支付密码，防止未确认即读取凭据。
    let display_room = preflight.room_name.as_deref().map_or_else(
        || preflight.room.to_string(),
        |name| format!("{name}（{}）", preflight.room),
    );
    let confirm_prompt = format!(
        "确认从校园卡扣款 {} {CURRENCY_CNY} 为宿舍“{display_room}”充值电费？",
        args.amount
    );
    let dry_run_hint = format!(
        "zzu ecard recharge-energy --room {} --amount {} --dry-run",
        preflight.room, args.amount
    );
    ctx.require_confirmation(args.is_confirmed, &confirm_prompt, &dry_run_hint)?;

    let payment_password =
        resolve_payment_secret(&session.account, args.is_payment_password_stdin, ctx)?;
    let payment_request = EnergyPaymentRequest {
        room: preflight.room.clone(),
        amount: args.amount,
        payment_password: payment_password.clone(),
    };
    // 非幂等资金扣款严禁重试；响应中断、网关未决、超时、解码或加解密异常一律强制返回 payment_outcome_unknown。
    session
        .port
        .recharge_energy(&payment_request)
        .await
        .map_err(CliError::into_payment_error)?;

    if args.is_save_payment_password {
        save_payment_password(&session.account, payment_password, ctx).map_err(|error| {
            error
                .after_success(format!(
                    "电费充值已完成，已扣款 {} 元，切勿重复充值",
                    args.amount
                ))
                .with_next_commands(["zzu ecard bills --today", "zzu ecard balance"])
        })?;
    }

    let output = preflight.into_output(false);
    ctx.output.render(&output, build_energy_recharge_table)
}

impl EnergyPreflight {
    fn into_output(self, is_dry_run: bool) -> EnergyRechargeOutput {
        EnergyRechargeOutput {
            is_dry_run,
            is_recharged: !is_dry_run,
            room: self.room.to_string(),
            room_name: self.room_name,
            amount: self.amount,
            remaining_energy_before: self.remaining_energy_before,
            card_balance_before: self.card_balance_before,
            estimated_balance_after: self.estimated_balance_after,
            is_balance_sufficient: self.is_balance_sufficient,
        }
    }
}

async fn preflight_energy_recharge(
    target: RechargeTarget,
    session: &mut ActiveEcardSession,
    ctx: &mut AppContext<'_>,
) -> CliResult<EnergyPreflight> {
    let energy = session
        .read(ctx, async |port| {
            port.energy_account(Some(&target.room)).await
        })
        .await?;
    let card_balance_before = session.read(ctx, async |port| port.balance().await).await?;
    let room_name = match energy
        .room_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        Some(name) => Some(name.to_owned()),
        None => resolve_room_display_name(&target.room, session, ctx).await?,
    };

    let amount_decimal = target.amount;
    let is_balance_sufficient = card_balance_before >= amount_decimal;

    Ok(EnergyPreflight {
        room: target.room,
        room_name,
        amount: target.amount,
        remaining_energy_before: energy.remaining_energy,
        card_balance_before,
        estimated_balance_after: card_balance_before - amount_decimal,
        is_balance_sufficient,
    })
}

async fn resolve_room_display_name(
    room: &RoomId,
    session: &mut ActiveEcardSession,
    ctx: &mut AppContext<'_>,
) -> CliResult<Option<String>> {
    let Some((building_path, room_path)) = room.as_ref().split_once("--") else {
        return Ok(None);
    };
    let Some((area, building_seg)) = building_path.split_once('-') else {
        return Ok(None);
    };
    let Some((level_seg, room_seg)) = room_path.split_once('-') else {
        return Ok(None);
    };
    let floor_path = format!("{building_path}--{level_seg}");

    let areas = session
        .read(ctx, async |port| port.locations("").await)
        .await?;
    let buildings = session
        .read(ctx, async |port| port.locations(area).await)
        .await?;
    let levels = session
        .read(ctx, async |port| port.locations(building_path).await)
        .await?;
    let rooms = session
        .read(ctx, async |port| port.locations(&floor_path).await)
        .await?;

    let area_name = areas.get(area).map(String::as_str);
    let building_name = buildings
        .get(building_path)
        .or_else(|| buildings.get(building_seg))
        .map(String::as_str);
    let level_name = levels
        .get(&floor_path)
        .or_else(|| levels.get(level_seg))
        .map(String::as_str);
    let room_label = rooms
        .get(room.as_ref())
        .or_else(|| rooms.get(room_seg))
        .map(String::as_str);

    let joined: String = [area_name, building_name, level_name, room_label]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect();
    Ok((!joined.is_empty()).then_some(joined))
}

fn resolve_payment_secret(
    account: &str,
    is_stdin: bool,
    ctx: &mut AppContext<'_>,
) -> CliResult<SecretString> {
    if let Some(secret) = ctx.resolve_payment_password(is_stdin)? {
        return validate_non_empty_payment_secret(secret);
    }
    let payload = ctx.load_vault()?;
    if let Some(saved) = payload
        .accounts
        .get(account)
        .and_then(|record| record.payment_password.clone())
    {
        return validate_non_empty_payment_secret(saved);
    }
    if !ctx.output.can_prompt() {
        return Err(CliError::missing_required_input(
            "非交互模式缺少校园卡支付密码",
            "请通过 --payment-password-stdin 或 ZZU_PAYMENT_PASSWORD_FILE 传入 6 位支付密码，或在交互终端执行并附加 --save-payment-password 保存至保险库。",
        )
        .with_human_action_required(true)
        .with_next_commands([
            "zzu ecard recharge-energy --amount <金额> --payment-password-stdin --yes",
        ]));
    }
    let prompted = ctx
        .output
        .prompter()
        .password("请输入 6 位校园卡支付密码")?;
    validate_non_empty_payment_secret(prompted)
}

fn validate_non_empty_payment_secret(secret: SecretString) -> CliResult<SecretString> {
    if secret.expose_secret().is_empty() {
        return Err(CliError::invalid_input(
            "校园卡支付密码不能为空",
            "请提供有效的 6 位校园卡支付密码。",
        ));
    }
    Ok(secret)
}

fn save_payment_password(
    account: &str,
    payment_password: SecretString,
    ctx: &mut AppContext<'_>,
) -> CliResult<()> {
    ctx.vault.update(|payload| {
        let record = payload
            .accounts
            .get_mut(account)
            .ok_or_else(|| missing_account_error(Some(account)))?;
        record.payment_password = Some(payment_password);
        Ok(())
    })
}

fn build_energy_recharge_table(item: &EnergyRechargeOutput) -> HumanView {
    let mode_label = if item.is_dry_run {
        if item.is_balance_sufficient {
            "预演（未扣款，余额充足）".to_owned()
        } else {
            let shortfall = item.amount - item.card_balance_before;
            format!("预演（卡余额不足，差 {shortfall} {CURRENCY_CNY}，请先充值校园卡）")
        }
    } else if item.is_recharged {
        "已扣款充值".to_owned()
    } else {
        "未执行".to_owned()
    };
    HumanView::detail()
        .with_preferred_columns([0])
        .with_row(["执行模式", mode_label.as_str()])
        .with_row(["房间号", item.room.as_str()])
        .with_row(["房间名称", item.room_name.as_deref().unwrap_or("-")])
        .with_row(["充值金额", &format!("{} {CURRENCY_CNY}", item.amount)])
        .with_row([
            "充值前剩余电量",
            &format!("{} kWh", item.remaining_energy_before),
        ])
        .with_row([
            "充值前卡余额",
            &format!("{} {CURRENCY_CNY}", item.card_balance_before),
        ])
        .with_row([
            "预估充值后卡余额",
            &format!("{} {CURRENCY_CNY}", item.estimated_balance_after),
        ])
}

// ---------------------------------------------------------------------------
// 校园卡网页收银台充值订单管理
// ---------------------------------------------------------------------------

async fn run_order(cmd: &EcardOrderCommand, ctx: &mut AppContext<'_>) -> CliResult<()> {
    match &cmd.subcommand {
        EcardOrderSubcommand::Config => run_order_config(ctx).await,
        EcardOrderSubcommand::Create(args) => run_order_create(args, ctx).await,
        EcardOrderSubcommand::Channels(args) => run_order_channels(args, ctx).await,
        EcardOrderSubcommand::Open(args) => run_order_open(args, ctx).await,
    }
}

async fn run_order_config(ctx: &mut AppContext<'_>) -> CliResult<()> {
    let mut session = ctx.ecard_session().await?;
    let config = session
        .read(ctx, async |port| port.recharge_config().await)
        .await?;
    let output = RechargeConfigOutput {
        amounts: config.amounts,
        is_browser_payment_enabled: config.is_browser_payment_enabled,
    };
    ctx.output.render(&output, build_recharge_config_table)
}

fn build_recharge_config_table(config: &RechargeConfigOutput) -> HumanView {
    let amounts_text = if config.amounts.is_empty() {
        "-".to_owned()
    } else {
        let joined = config
            .amounts
            .iter()
            .map(Decimal::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        format!("{joined} {CURRENCY_CNY}")
    };
    let status = if config.is_browser_payment_enabled {
        "已开放"
    } else {
        "未开放"
    };
    HumanView::detail()
        .with_row(["网页收银台状态", status])
        .with_row(["可选充值面额", &amounts_text])
}

async fn run_order_create(args: &EcardOrderCreateArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    validate_recharge_amount(args.amount)?;

    let mut session = ctx.ecard_session().await?;
    let config = session
        .read(ctx, async |port| port.recharge_config().await)
        .await?;
    if !config.is_browser_payment_enabled {
        return Err(CliError::new(
            ErrorCode::Remote,
            "校园卡服务当前未开放网页收银台充值",
            "请稍后执行 zzu ecard order config 重新检查收银台开放状态。",
        )
        .with_next_commands(["zzu ecard order config"]));
    }

    if args.is_dry_run {
        let output = OrderSummaryOutput {
            is_dry_run: true,
            is_created: false,
            order_id: None,
            amount: args.amount,
            currency: CURRENCY_CNY.to_owned(),
        };
        return ctx.output.render(&output, build_order_summary_table);
    }

    let order = session.port.create_recharge_order(args.amount).await?;
    let order_id = order.id().to_owned();
    let order_amount = order.amount();
    save_pending_order(&session.account, order, ctx).map_err(|error| {
        error.after_success(format!(
            "远端订单 {order_id} 已创建，金额 {order_amount} 元，请勿重复下单"
        ))
    })?;

    let output = OrderSummaryOutput {
        is_dry_run: false,
        is_created: true,
        order_id: Some(order_id),
        amount: order_amount,
        currency: CURRENCY_CNY.to_owned(),
    };
    ctx.output.render(&output, build_order_summary_table)
}

fn save_pending_order(
    account: &str,
    order: RechargeOrder,
    ctx: &mut AppContext<'_>,
) -> CliResult<()> {
    ctx.vault.update(|payload| {
        let record = payload
            .accounts
            .get_mut(account)
            .ok_or_else(|| missing_account_error(Some(account)))?;
        record.record_pending_order(order);
        Ok(())
    })
}

fn build_order_summary_table(item: &OrderSummaryOutput) -> HumanView {
    let status = if item.is_dry_run {
        "预演（未下单）"
    } else if item.is_created {
        "已创建并缓存"
    } else {
        "未创建"
    };
    HumanView::detail()
        .with_row(["执行状态", status])
        .with_row(["订单号", item.order_id.as_deref().unwrap_or("-")])
        .with_row(["充值金额", &format!("{} {}", item.amount, item.currency)])
}

async fn run_order_channels(
    args: &EcardOrderChannelsArgs,
    ctx: &mut AppContext<'_>,
) -> CliResult<()> {
    let order_id = normalize_non_empty_id(&args.order_id, "订单号 --order-id")?;
    let order = load_pending_order(order_id, ctx)?;
    let mut session = ctx.ecard_session().await?;
    let channels = session
        .read(ctx, async |port| port.payment_channels(&order).await)
        .await?;
    let items: Vec<PaymentChannelItem> = channels
        .into_iter()
        .map(|channel| PaymentChannelItem {
            id: channel.id,
            name: channel.name,
            account_id: channel.account_id,
        })
        .collect();
    ctx.output
        .render(&items, |rows| build_payment_channels_table(rows))
}

async fn run_order_open(args: &EcardOrderOpenArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    let order_id = normalize_non_empty_id(&args.order_id, "订单号 --order-id")?;
    let channel_id = args
        .channel_id
        .as_deref()
        .map(|raw| normalize_non_empty_id(raw, "支付渠道编码 --channel-id"))
        .transpose()?
        .map(str::to_owned);
    let order = load_pending_order(order_id, ctx)?;

    let checkout_url = if let Some(target_channel_id) = channel_id.as_deref() {
        let mut session = ctx.ecard_session().await?;
        let channels = session
            .read(ctx, async |port| port.payment_channels(&order).await)
            .await?;
        let channel = channels
            .into_iter()
            .find(|item| item.id == target_channel_id)
            .ok_or_else(|| {
                CliError::not_found(
                    format!("订单 {order_id} 不存在支付渠道 {target_channel_id}"),
                    "请先查询该订单的可用支付渠道后再指定 --channel-id。",
                )
                .with_next_commands([format!("zzu ecard order channels --order-id {order_id}")])
            })?;
        order
            .checkout_url_for(&channel)
            .map_err(|error| CliError::from_zzu(&error))?
    } else {
        order.checkout_url().clone()
    };
    let output = OrderCheckoutOutput {
        order_id: order.id().to_owned(),
        amount: order.amount(),
        channel_id,
        url: checkout_url.into(),
    };
    ctx.output.render(&output, build_order_checkout_table)
}

fn normalize_non_empty_id<'a>(raw: &'a str, label: &str) -> CliResult<&'a str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::invalid_input(
            format!("{label}不能为空"),
            format!("请传入有效的{label}。"),
        ));
    }
    Ok(trimmed)
}

fn load_pending_order(order_id: &str, ctx: &mut AppContext<'_>) -> CliResult<RechargeOrder> {
    let payload = ctx.load_vault()?;
    let requested = ctx.requested_account().map(str::to_owned);
    let record = payload
        .resolve_account(requested.as_deref())
        .ok_or_else(|| missing_account_error(requested.as_deref()))?;
    record.find_pending_order(order_id).cloned().ok_or_else(|| {
        CliError::not_found(
            format!("本地保险库中未找到充值订单 {order_id}"),
            "保险库按账号保留最近 10 笔订单，请核对订单号或重新创建充值订单。",
        )
        .with_next_commands(["zzu ecard order create --amount 50 --dry-run"])
    })
}

fn build_payment_channels_table(items: &[PaymentChannelItem]) -> HumanView {
    let mut table = HumanView::new(["渠道编码", "渠道名称", "收款账户"])
        .with_empty_message("当前订单没有可用支付渠道");
    for item in items {
        table.push_row([
            item.id.as_str(),
            item.name.as_str(),
            item.account_id.as_deref().unwrap_or("-"),
        ]);
    }
    table
}

fn build_order_checkout_table(output: &OrderCheckoutOutput) -> HumanView {
    HumanView::link(
        format!(
            "订单号 {}  {} {CURRENCY_CNY}  渠道 {}",
            output.order_id,
            output.amount,
            output.channel_id.as_deref().unwrap_or("默认")
        ),
        &output.url,
    )
}

#[cfg(test)]
pub(super) mod tests {
    pub(in crate::cmd) fn seed_contract(path: &str, harness: &TestHarness) {
        let order = make_test_recharge_order("ORD-1", 50);
        if path.starts_with("ecard order") {
            harness
                .vault()
                .update(|payload| {
                    payload
                        .resolve_account_mut(None)
                        .unwrap()
                        .record_pending_order(order.clone());
                    Ok(())
                })
                .unwrap();
        }
        seed_four_level_locations(harness);
        harness.stub.configure(|state| {
            state.transactions_result = Some(Ok(vec![zzu::ecard::Transaction {
                id: "1".into(),
                time: "2026-11-27T12:00:00+08:00[Asia/Shanghai]".parse().unwrap(),
                amount: Decimal::from(-20),
                merchant_name: "宿舍".into(),
                summary: "电费".into(),
                is_refund: false,
            }]));
            state.energy_account_result =
                Some(Ok(make_energy_account("1-2--3-301", Some("301"), 10.0)));
            state.create_order_result = Some(Ok(order));
            state.payment_channels_result = Some(Ok(vec![zzu::ecard::PaymentChannel {
                id: "0106".into(),
                name: "支付宝".into(),
                account_id: None,
            }]));
        });
    }
    use crate::cli::OutputFormat;
    use jiff::{civil::DateTime, tz::TimeZone};
    use serde_json::Value;

    use super::*;
    use crate::{
        error::{EXIT_GENERAL, EXIT_INVALID_INPUT, EXIT_NOT_FOUND},
        output::ScriptedPrompter,
        session::test_util::{TestHarness, make_test_recharge_order},
    };

    fn ecard_cmd(subcommand: EcardSubcommand) -> EcardCommand {
        EcardCommand { subcommand }
    }

    fn order_cmd(subcommand: EcardOrderSubcommand) -> EcardCommand {
        ecard_cmd(EcardSubcommand::Order(EcardOrderCommand { subcommand }))
    }

    fn make_energy_account(room: &str, room_name: Option<&str>, remaining: f64) -> EnergyAccount {
        EnergyAccount {
            room: room.parse().expect("valid test room"),
            room_name: room_name.map(str::to_owned),
            remaining_energy: remaining,
            unit_price: Some(Decimal::new(57, 2)),
            electricity_balance: None,
            card_balance: Some(Decimal::new(8850, 2)),
            status: Some("正常".to_owned()),
        }
    }

    fn seed_four_level_locations(harness: &TestHarness) {
        harness.stub.configure(|state| {
            state.locations_map.insert(
                String::new(),
                Ok(BTreeMap::from([("1".to_owned(), "主校区".to_owned())])),
            );
            state.locations_map.insert(
                "1".to_owned(),
                Ok(BTreeMap::from([("1-2".to_owned(), "松园2号楼".to_owned())])),
            );
            state.locations_map.insert(
                "1-2".to_owned(),
                Ok(BTreeMap::from([(
                    "1-2--3".to_owned(),
                    "照明房间".to_owned(),
                )])),
            );
            state.locations_map.insert(
                "1-2--3".to_owned(),
                Ok(BTreeMap::from([(
                    "1-2--3-301".to_owned(),
                    "301房间".to_owned(),
                )])),
            );
        });
    }

    #[test]
    fn validators_enforce_recharge_amount_precision_location_parents_and_bills_date_ranges() {
        for bad_amount in ["0", "-0.01", "0.001", "10.101", "1.0000000000000001"] {
            let dec: Decimal = bad_amount.parse().unwrap();
            let err = validate_recharge_amount(dec).unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidInput, "{bad_amount}");
        }
        for good_amount in ["0.01", "10", "12.3400", "500.5"] {
            let dec: Decimal = good_amount.parse().unwrap();
            validate_recharge_amount(dec).expect(good_amount);
        }

        for good_parent in ["", "1", "1-2", "1-2--3"] {
            validate_location_parent(good_parent).expect(good_parent);
        }
        for bad_parent in ["1 2", "1-", "-2", "1--2", "1-2-3", "1-2--", "1-2--3-301"] {
            let err = validate_location_parent(bad_parent).unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidInput, "{bad_parent}");
        }

        let today = Date::constant(2026, 11, 27);
        assert_eq!(
            resolve_bills_date_range(
                &EcardBillsArgs {
                    is_today: false,
                    days: None,
                    start_date: None,
                    end_date: Some(Date::constant(2026, 11, 20)),
                    kind: None,
                    page: 1,
                    page_size: None,
                },
                today,
            )
            .unwrap(),
            (Date::constant(2026, 11, 14), Date::constant(2026, 11, 20))
        );
        assert_eq!(
            resolve_bills_date_range(
                &EcardBillsArgs {
                    is_today: false,
                    days: None,
                    start_date: Some(Date::constant(2026, 11, 25)),
                    end_date: None,
                    kind: None,
                    page: 1,
                    page_size: None,
                },
                today,
            )
            .unwrap(),
            (Date::constant(2026, 11, 25), today)
        );

        for conflicting in [
            EcardBillsArgs {
                is_today: true,
                days: Some(7),
                start_date: None,
                end_date: None,
                kind: None,
                page: 1,
                page_size: None,
            },
            EcardBillsArgs {
                is_today: true,
                days: None,
                start_date: Some(Date::constant(2026, 11, 20)),
                end_date: None,
                kind: None,
                page: 1,
                page_size: None,
            },
            EcardBillsArgs {
                is_today: false,
                days: Some(7),
                start_date: None,
                end_date: Some(Date::constant(2026, 11, 27)),
                kind: None,
                page: 1,
                page_size: None,
            },
            EcardBillsArgs {
                is_today: false,
                days: Some(0),
                start_date: None,
                end_date: None,
                kind: None,
                page: 1,
                page_size: None,
            },
            EcardBillsArgs {
                is_today: false,
                days: None,
                start_date: Some(Date::constant(2026, 11, 28)),
                end_date: Some(Date::constant(2026, 11, 27)),
                kind: None,
                page: 1,
                page_size: None,
            },
        ] {
            let err = resolve_bills_date_range(&conflicting, today).unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidInput, "{conflicting:?}");
        }
    }

    #[tokio::test]
    async fn bills_resolves_date_ranges_and_rejects_invalid_bounds_before_network() {
        let shanghai = TimeZone::get("Asia/Shanghai").expect("shanghai tz");
        let fixed_now = DateTime::constant(2026, 11, 27, 12, 0, 0, 0)
            .to_zoned_datetime(shanghai.clone())
            .expect("fixed shanghai now");
        let mut harness = TestHarness::new();
        harness.now_epoch_secs = fixed_now.timestamp().as_second();
        harness = harness.with_logged_in_account("202400000001");
        let tx_time = DateTime::constant(2026, 11, 27, 11, 30, 0, 0)
            .to_zoned_datetime(shanghai)
            .expect("zoned time");
        harness.stub.configure(|state| {
            state.transactions_result = Some(Ok(vec![Transaction {
                id: "TX-1001".to_owned(),
                time: tx_time,
                amount: Decimal::new(-1850, 2),
                merchant_name: "柳园餐厅".to_owned(),
                summary: "食堂消费".to_owned(),
                is_refund: false,
            }]));
        });
        let stdout = harness.stdout.clone();
        let stub = harness.stub.clone();
        let mut ctx = harness.context();

        // 默认查询含今日（2026-11-27）在内的最近 7 天，即 2026-11-21..=2026-11-27，默认每页 30 条。
        run(
            &ecard_cmd(EcardSubcommand::Bills(EcardBillsArgs {
                is_today: false,
                days: None,
                start_date: None,
                end_date: None,
                kind: None,
                page: 1,
                page_size: None,
            })),
            &mut ctx,
        )
        .await
        .expect("default bills query");

        let items: Vec<Transaction> =
            serde_json::from_str(stdout.text().trim()).expect("valid transactions json");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "TX-1001");
        assert_eq!(items[0].amount.to_string(), "-18.50");

        // 指定 --today 与 --kind consumption --page 2 --page-size 15。
        stdout.clear();
        run(
            &ecard_cmd(EcardSubcommand::Bills(EcardBillsArgs {
                is_today: true,
                days: None,
                start_date: None,
                end_date: None,
                kind: Some(CliTransactionKind::Consumption),
                page: 2,
                page_size: Some(15),
            })),
            &mut ctx,
        )
        .await
        .expect("today bills query");

        let calls = stub
            .state()
            .lock()
            .expect("lock")
            .transactions_calls
            .clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].query.start_date, Date::constant(2026, 11, 21));
        assert_eq!(calls[0].query.end_date, Date::constant(2026, 11, 27));
        assert_eq!(calls[0].page, 1);
        assert_eq!(calls[0].page_size, Some(30));

        assert_eq!(calls[1].query.start_date, Date::constant(2026, 11, 27));
        assert_eq!(calls[1].query.end_date, Date::constant(2026, 11, 27));
        assert_eq!(
            calls[1].query.kind,
            Some(zzu::ecard::TransactionKind::Consumption)
        );
        assert_eq!(calls[1].page, 2);
        assert_eq!(calls[1].page_size, Some(15));

        // 非法分页在访问网络前即被拒绝。
        let err = run(
            &ecard_cmd(EcardSubcommand::Bills(EcardBillsArgs {
                is_today: true,
                days: None,
                start_date: None,
                end_date: None,
                kind: None,
                page: 0,
                page_size: None,
            })),
            &mut ctx,
        )
        .await
        .expect_err("page 0 must fail before network");
        assert_eq!(err.exit_code(), EXIT_INVALID_INPUT);
        assert_eq!(stub.state().lock().unwrap().transactions_calls.len(), 2);
    }

    #[tokio::test]
    async fn rooms_and_set_room_validate_ids_and_persist_default_room() {
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        seed_four_level_locations(&harness);
        let stdout = harness.stdout.clone();
        let mut ctx = harness.context();

        run(
            &ecard_cmd(EcardSubcommand::Rooms(EcardRoomsArgs {
                parent: "1-2".to_owned(),
            })),
            &mut ctx,
        )
        .await
        .expect("rooms query");
        let locations: Vec<LocationItem> =
            serde_json::from_str(stdout.text().trim()).expect("valid locations json");
        assert_eq!(
            locations,
            vec![LocationItem {
                id: "1-2--3".to_owned(),
                name: "照明房间".to_owned(),
            }]
        );

        let bad_parent = run(
            &ecard_cmd(EcardSubcommand::Rooms(EcardRoomsArgs {
                parent: "1-2--3-301".to_owned(),
            })),
            &mut ctx,
        )
        .await
        .expect_err("full room id is invalid parent");
        assert_eq!(bad_parent.exit_code(), EXIT_INVALID_INPUT);

        // 非法四段房间号须返回退出码 2。
        let bad_room = run(
            &ecard_cmd(EcardSubcommand::SetRoom(EcardSetRoomArgs {
                room: "1-2-3-301".to_owned(),
            })),
            &mut ctx,
        )
        .await
        .expect_err("invalid room format must fail");
        assert_eq!(bad_room.exit_code(), EXIT_INVALID_INPUT);

        // 合法房间号写入保险库并回显 DefaultRoomOutput。
        stdout.clear();
        run(
            &ecard_cmd(EcardSubcommand::SetRoom(EcardSetRoomArgs {
                room: "1-2--3-301".to_owned(),
            })),
            &mut ctx,
        )
        .await
        .expect("set-room should persist");
        let saved_out: DefaultRoomOutput =
            serde_json::from_str(stdout.text().trim()).expect("valid default room json");
        assert_eq!(saved_out.account, "202400000001");
        assert_eq!(saved_out.room, "1-2--3-301");

        let reloaded = ctx.load_vault().expect("reload vault");
        assert_eq!(
            reloaded.accounts["202400000001"]
                .default_room
                .as_ref()
                .map(AsRef::as_ref),
            Some("1-2--3-301")
        );
    }

    #[tokio::test]
    async fn energy_prefers_local_default_room_and_falls_back_to_remote() {
        // 1. 本地未设置默认房间时回退查询远端 default_room。
        let mut remote_harness = TestHarness::new().with_logged_in_account("202400000001");
        remote_harness.stub.configure(|state| {
            state.default_room_result = Some(Ok("1-2--3-301".parse().expect("valid room")));
            state.energy_account_result = Some(Ok(make_energy_account(
                "1-2--3-301",
                Some("主校区松园2号楼照明房间301房间"),
                42.5,
            )));
        });
        let remote_stdout = remote_harness.stdout.clone();
        let mut remote_ctx = remote_harness.context();

        run(
            &ecard_cmd(EcardSubcommand::Energy(EcardEnergyArgs { room: None })),
            &mut remote_ctx,
        )
        .await
        .expect("energy query via remote default room");
        let parsed: EnergyAccount =
            serde_json::from_str(remote_stdout.text().trim()).expect("valid energy json");
        assert_eq!(parsed.room.as_ref(), "1-2--3-301");
        assert!((parsed.remaining_energy - 42.5).abs() < f64::EPSILON);

        // 2. 本地 Vault 已保存 default_room 时直接采用，无需调用远端 default_room。
        let mut local_harness = TestHarness::new().with_logged_in_account("202400000001");
        local_harness.stub.configure(|state| {
            state.default_room_result = Some(Err(CliError::not_found("不应触发远端查询", "")));
            state.energy_account_result = Some(Ok(make_energy_account(
                "2-5--4-408",
                Some("本地默认宿舍"),
                66.0,
            )));
        });
        let local_stdout = local_harness.stdout.clone();
        let mut local_ctx = local_harness.context();
        run(
            &ecard_cmd(EcardSubcommand::SetRoom(EcardSetRoomArgs {
                room: "2-5--4-408".to_owned(),
            })),
            &mut local_ctx,
        )
        .await
        .expect("save local default room");
        local_stdout.clear();

        run(
            &ecard_cmd(EcardSubcommand::Energy(EcardEnergyArgs { room: None })),
            &mut local_ctx,
        )
        .await
        .expect("energy query should use local default room");
        let local_parsed: EnergyAccount =
            serde_json::from_str(local_stdout.text().trim()).expect("valid local energy json");
        assert_eq!(local_parsed.room.as_ref(), "2-5--4-408");
    }

    #[tokio::test]
    async fn recharge_energy_dry_run_resolves_four_level_room_name_without_charging() {
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        seed_four_level_locations(&harness);
        harness.stub.configure(|state| {
            state.energy_account_result = Some(Ok(make_energy_account("1-2--3-301", None, 12.5)));
            state.balance_result = Some(Ok(Decimal::new(8850, 2)));
        });
        let stdout = harness.stdout.clone();
        let stub = harness.stub.clone();
        let mut ctx = harness.context();

        run(
            &ecard_cmd(EcardSubcommand::RechargeEnergy(EcardRechargeEnergyArgs {
                room: Some("1-2--3-301".to_owned()),
                amount: Decimal::new(5001, 2),
                is_payment_password_stdin: false,
                is_save_payment_password: false,
                is_dry_run: true,
                is_confirmed: false,
            })),
            &mut ctx,
        )
        .await
        .expect("dry-run should succeed without password or --yes");

        let parsed: EnergyRechargeOutput =
            serde_json::from_str(stdout.text().trim()).expect("valid dry-run json");
        assert!(parsed.is_dry_run);
        assert!(!parsed.is_recharged);
        assert_eq!(parsed.room, "1-2--3-301");
        assert_eq!(
            parsed.room_name.as_deref(),
            Some("主校区松园2号楼照明房间301房间")
        );
        assert_eq!(parsed.amount, Decimal::new(5001, 2));
        assert_eq!(parsed.card_balance_before.to_string(), "88.50");
        assert_eq!(parsed.estimated_balance_after.to_string(), "38.49");

        let state = stub.state().lock().expect("lock");
        assert_eq!(state.locations_calls, vec!["", "1", "1-2", "1-2--3"]);
        assert!(
            state.recharge_calls.is_empty(),
            "dry-run must never trigger recharge_energy"
        );
    }

    #[tokio::test]
    async fn recharge_energy_dry_run_allows_insufficient_balance_and_warns_in_table() {
        let mut low_dry = TestHarness::new().with_logged_in_account("202400000001");
        seed_four_level_locations(&low_dry);
        low_dry.stub.configure(|state| {
            state.energy_account_result = Some(Ok(make_energy_account("1-2--3-301", None, 84.35)));
            state.balance_result = Some(Ok(Decimal::new(46, 2)));
        });
        let low_dry_stdout = low_dry.stdout.clone();
        let low_dry_stub = low_dry.stub.clone();
        let mut ctx = low_dry.context();
        run(
            &ecard_cmd(EcardSubcommand::RechargeEnergy(EcardRechargeEnergyArgs {
                room: Some("1-2--3-301".to_owned()),
                amount: Decimal::from(1),
                is_payment_password_stdin: false,
                is_save_payment_password: false,
                is_dry_run: true,
                is_confirmed: false,
            })),
            &mut ctx,
        )
        .await
        .expect("dry-run must succeed even when balance is insufficient");
        let dry_out: EnergyRechargeOutput =
            serde_json::from_str(low_dry_stdout.text().trim()).expect("valid dry-run json");
        assert!(dry_out.is_dry_run);
        assert!(!dry_out.is_recharged);
        assert!(!dry_out.is_balance_sufficient);
        assert_eq!(
            dry_out.room_name.as_deref(),
            Some("主校区松园2号楼照明房间301房间")
        );
        assert_eq!(dry_out.card_balance_before.to_string(), "0.46");
        assert_eq!(dry_out.estimated_balance_after.to_string(), "-0.54");
        assert_eq!(
            low_dry_stub
                .state()
                .lock()
                .expect("lock")
                .recharge_calls
                .len(),
            0
        );

        let low_table = build_energy_recharge_table(&dry_out);
        assert!(low_table.rows.iter().any(|row| {
            row[0] == "执行模式" && row[1] == "预演（卡余额不足，差 0.54 CNY，请先充值校园卡）"
        }));
        let sufficient_table = build_energy_recharge_table(&EnergyRechargeOutput {
            card_balance_before: Decimal::new(1000, 2),
            estimated_balance_after: Decimal::new(900, 2),
            is_balance_sufficient: true,
            ..dry_out
        });
        assert!(
            sufficient_table
                .rows
                .iter()
                .any(|row| row[0] == "执行模式" && row[1] == "预演（未扣款，余额充足）")
        );
    }

    #[tokio::test]
    async fn recharge_energy_blocks_real_charge_when_balance_low_or_unconfirmed() {
        let mut low_real = TestHarness::new().with_logged_in_account("202400000001");
        low_real.stub.configure(|state| {
            state.energy_account_result = Some(Ok(make_energy_account(
                "1-2--3-301",
                Some("主校区松园2号楼照明房间301房间"),
                5.0,
            )));
            state.balance_result = Some(Ok(Decimal::new(2000, 2)));
        });
        let low_real_stub = low_real.stub.clone();
        let mut ctx = low_real.context();
        let err = run(
            &ecard_cmd(EcardSubcommand::RechargeEnergy(EcardRechargeEnergyArgs {
                room: Some("1-2--3-301".to_owned()),
                amount: Decimal::from(50),
                is_payment_password_stdin: false,
                is_save_payment_password: false,
                is_dry_run: false,
                is_confirmed: true,
            })),
            &mut ctx,
        )
        .await
        .expect_err("real charge with insufficient balance must fail");
        assert_eq!(err.exit_code(), EXIT_GENERAL);
        assert_eq!(
            low_real_stub
                .state()
                .lock()
                .expect("lock")
                .recharge_calls
                .len(),
            0
        );

        let mut unconfirmed = TestHarness::new().with_logged_in_account("202400000001");
        unconfirmed.stub.configure(|state| {
            state.energy_account_result = Some(Ok(make_energy_account(
                "1-2--3-301",
                Some("主校区松园2号楼照明房间301房间"),
                10.0,
            )));
            state.balance_result = Some(Ok(Decimal::new(10000, 2)));
        });
        let unconfirmed_stub = unconfirmed.stub.clone();
        let mut ctx = unconfirmed.context();
        let err = run(
            &ecard_cmd(EcardSubcommand::RechargeEnergy(EcardRechargeEnergyArgs {
                room: Some("1-2--3-301".to_owned()),
                amount: Decimal::from(30),
                is_payment_password_stdin: false,
                is_save_payment_password: false,
                is_dry_run: false,
                is_confirmed: false,
            })),
            &mut ctx,
        )
        .await
        .expect_err("missing --yes in non-tty must fail");
        assert_eq!(err.exit_code(), EXIT_INVALID_INPUT);
        assert_eq!(err.code(), ErrorCode::ConfirmationRequired);
        assert_eq!(
            unconfirmed_stub
                .state()
                .lock()
                .expect("lock")
                .recharge_calls
                .len(),
            0
        );

        let missing_pw_err = run(
            &ecard_cmd(EcardSubcommand::RechargeEnergy(EcardRechargeEnergyArgs {
                room: Some("1-2--3-301".to_owned()),
                amount: Decimal::from(30),
                is_payment_password_stdin: false,
                is_save_payment_password: false,
                is_dry_run: false,
                is_confirmed: true,
            })),
            &mut ctx,
        )
        .await
        .expect_err("missing payment password in non-tty must fail before charge");
        assert_eq!(missing_pw_err.exit_code(), EXIT_INVALID_INPUT);
        assert_eq!(missing_pw_err.code(), ErrorCode::MissingRequiredInput);
        assert_eq!(
            unconfirmed_stub
                .state()
                .lock()
                .unwrap()
                .recharge_calls
                .len(),
            0
        );
    }

    #[tokio::test]
    async fn recharge_energy_maps_ambiguous_failures_to_payment_outcome_unknown() {
        for injected in [
            CliError::timeout("电费扣款响应超时"),
            CliError::new(ErrorCode::Transport, "响应中断", "").with_retryable(true),
            CliError::new(ErrorCode::Http, "网关未返回扣款结果", ""),
            CliError::new(ErrorCode::Decode, "响应缺少 success", ""),
            CliError::new(ErrorCode::Crypto, "SM4 解密失败", ""),
        ] {
            let mut harness = TestHarness::new()
                .with_logged_in_account("202400000001")
                .with_stdin(b"654321\n");
            harness.stub.configure(|state| {
                state.energy_account_result = Some(Ok(make_energy_account(
                    "1-2--3-301",
                    Some("主校区松园2号楼照明房间301房间"),
                    10.0,
                )));
                state.balance_result = Some(Ok(Decimal::new(10000, 2)));
                state.recharge_energy_result = Some(Err(injected));
            });
            let stub = harness.stub.clone();
            let mut ctx = harness.context();

            let err = run(
                &ecard_cmd(EcardSubcommand::RechargeEnergy(EcardRechargeEnergyArgs {
                    room: Some("1-2--3-301".to_owned()),
                    amount: Decimal::from(30),
                    is_payment_password_stdin: true,
                    is_save_payment_password: true,
                    is_dry_run: false,
                    is_confirmed: true,
                })),
                &mut ctx,
            )
            .await
            .expect_err("ambiguous recharge error must fail");
            assert_eq!(err.exit_code(), EXIT_GENERAL);
            assert_eq!(err.code(), ErrorCode::PaymentOutcomeUnknown);
            assert!(!err.is_retryable());
            assert!(err.is_human_action_required());
            assert_eq!(
                err.envelope().next_commands,
                vec!["zzu ecard bills --today", "zzu ecard balance"]
            );
            assert_eq!(
                stub.state().lock().expect("lock").recharge_calls,
                vec![("1-2--3-301".to_owned(), Decimal::from(30))]
            );
            let reloaded = ctx.load_vault().expect("reload vault");
            assert!(reloaded.accounts["202400000001"].payment_password.is_none());
        }
    }

    #[tokio::test]
    async fn recharge_energy_succeeds_interactively_and_persists_password_without_leaks() {
        let mut harness = TestHarness::new()
            .with_tty(true)
            .with_format(OutputFormat::Json)
            .with_prompter(Box::new(
                ScriptedPrompter::new()
                    .with_confirm(true)
                    .with_password("987654"),
            ))
            .with_logged_in_account("202400000001");
        harness.stub.configure(|state| {
            state.energy_account_result = Some(Ok(make_energy_account(
                "1-2--3-301",
                Some("主校区松园2号楼照明房间301房间"),
                10.0,
            )));
            state.balance_result = Some(Ok(Decimal::new(10000, 2)));
            state.recharge_energy_result = Some(Ok(()));
        });
        let stdout = harness.stdout.clone();
        let stderr = harness.stderr.clone();
        let mut ctx = harness.context();

        run(
            &ecard_cmd(EcardSubcommand::RechargeEnergy(EcardRechargeEnergyArgs {
                room: Some("1-2--3-301".to_owned()),
                amount: Decimal::from(30),
                is_payment_password_stdin: false,
                is_save_payment_password: true,
                is_dry_run: false,
                is_confirmed: false,
            })),
            &mut ctx,
        )
        .await
        .expect("interactive recharge should succeed");

        let out_text = stdout.text();
        assert!(!out_text.contains("987654"));
        assert!(!stderr.text().contains("987654"));
        let parsed: EnergyRechargeOutput =
            serde_json::from_str(out_text.trim()).expect("valid recharge output");
        assert!(!parsed.is_dry_run);
        assert!(parsed.is_recharged);
        assert_eq!(parsed.estimated_balance_after.to_string(), "70.00");

        let persisted = ctx.load_vault().expect("reload vault");
        assert_eq!(
            persisted.accounts["202400000001"]
                .payment_password
                .as_ref()
                .map(ExposeSecret::expose_secret),
            Some("987654")
        );
    }

    #[tokio::test]
    async fn order_preview_checks_browser_payment_without_creating_an_order() {
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        harness.stub.configure(|state| {
            state.recharge_config_result = Some(Ok(RechargeConfig {
                amounts: [20, 50, 100].map(Decimal::from).to_vec(),
                is_browser_payment_enabled: true,
            }));
        });
        let stdout = harness.stdout.clone();
        let stub = harness.stub.clone();
        let mut ctx = harness.context();

        run(&order_cmd(EcardOrderSubcommand::Config), &mut ctx)
            .await
            .expect("order config");
        let config_out: RechargeConfigOutput =
            serde_json::from_str(stdout.text().trim()).expect("valid config json");
        assert_eq!(
            config_out.amounts,
            [20, 50, 100].map(Decimal::from).to_vec()
        );
        assert!(config_out.is_browser_payment_enabled);

        stdout.clear();
        run(
            &order_cmd(EcardOrderSubcommand::Create(EcardOrderCreateArgs {
                amount: Decimal::from(50),
                is_dry_run: true,
            })),
            &mut ctx,
        )
        .await
        .expect("order create dry-run");
        let dry_summary: OrderSummaryOutput =
            serde_json::from_str(stdout.text().trim()).expect("valid dry-run summary");
        assert!(dry_summary.is_dry_run);
        assert!(!dry_summary.is_created);
        assert_eq!(dry_summary.order_id, None);
        assert_eq!(
            stub.state()
                .lock()
                .expect("lock")
                .created_order_amounts
                .len(),
            0
        );

        // 服务端关闭网页充值时必须直接拒绝。
        stub.configure(|state| {
            state.recharge_config_result = Some(Ok(RechargeConfig {
                amounts: [20, 50].map(Decimal::from).to_vec(),
                is_browser_payment_enabled: false,
            }));
        });
        let disabled_err = run(
            &order_cmd(EcardOrderSubcommand::Create(EcardOrderCreateArgs {
                amount: Decimal::from(50),
                is_dry_run: true,
            })),
            &mut ctx,
        )
        .await
        .expect_err("disabled browser payment must fail");
        assert_eq!(disabled_err.exit_code(), EXIT_GENERAL);
    }

    #[tokio::test]
    async fn order_create_and_channels_persist_in_vault_without_leaking_payment() {
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        harness.stub.configure(|state| {
            state.create_order_result = Some(Ok(make_test_recharge_order("ORD-20261127", 50)));
            state.payment_channels_result = Some(Ok(vec![
                PaymentChannel {
                    id: "0106".to_owned(),
                    name: "支付宝".to_owned(),
                    account_id: None,
                },
                PaymentChannel {
                    id: "0201".to_owned(),
                    name: "微信支付".to_owned(),
                    account_id: Some("wx-acc-1".to_owned()),
                },
            ]));
        });
        let stdout = harness.stdout.clone();
        let stderr = harness.stderr.clone();
        let mut ctx = harness.context();

        run(
            &order_cmd(EcardOrderSubcommand::Create(EcardOrderCreateArgs {
                amount: Decimal::from(50),
                is_dry_run: false,
            })),
            &mut ctx,
        )
        .await
        .expect("order create");
        let create_text = stdout.text();
        for secret_marker in [
            "test-order-payment-secret",
            "checkoutUrl",
            "payment.v.zzu.edu.cn",
            "orderInfo",
        ] {
            assert!(
                !create_text.contains(secret_marker),
                "order create leaked {secret_marker}"
            );
            assert!(!stderr.text().contains(secret_marker));
        }
        let create_json: Value = serde_json::from_str(create_text.trim()).expect("valid json");
        assert!(create_json.get("payment").is_none());
        let summary: OrderSummaryOutput =
            serde_json::from_value(create_json).expect("valid order summary");
        assert!(!summary.is_dry_run);
        assert!(summary.is_created);
        assert_eq!(summary.order_id.as_deref(), Some("ORD-20261127"));

        stdout.clear();
        run(
            &order_cmd(EcardOrderSubcommand::Channels(EcardOrderChannelsArgs {
                order_id: "ORD-20261127".to_owned(),
            })),
            &mut ctx,
        )
        .await
        .expect("order channels");
        let channels: Vec<PaymentChannelItem> =
            serde_json::from_str(stdout.text().trim()).expect("valid channels json");
        assert_eq!(channels.len(), 2);
        assert_eq!(channels[0].id, "0106");
        assert_eq!(channels[1].account_id.as_deref(), Some("wx-acc-1"));

        let missing_order = run(
            &order_cmd(EcardOrderSubcommand::Channels(EcardOrderChannelsArgs {
                order_id: "ORD-NONEXISTENT".to_owned(),
            })),
            &mut ctx,
        )
        .await
        .expect_err("unknown order must return exit code 7");
        assert_eq!(missing_order.exit_code(), EXIT_NOT_FOUND);
        assert_eq!(missing_order.code(), ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn order_open_returns_default_or_channel_url_and_rejects_unknown_channels() {
        let order = make_test_recharge_order("ORD-20261127", 50);
        let channel = PaymentChannel {
            id: "0106".to_owned(),
            name: "支付宝".to_owned(),
            account_id: None,
        };
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        harness.stub.configure(|state| {
            state.create_order_result = Some(Ok(order.clone()));
            state.payment_channels_result = Some(Ok(vec![channel.clone()]));
        });
        let stdout = harness.stdout.clone();
        let stderr = harness.stderr.clone();
        let mut ctx = harness.context();

        run(
            &order_cmd(EcardOrderSubcommand::Create(EcardOrderCreateArgs {
                amount: Decimal::from(50),
                is_dry_run: false,
            })),
            &mut ctx,
        )
        .await
        .expect("seed order in vault");

        let channel_url = order.checkout_url_for(&channel).expect("channel URL");
        for (channel_id, expected_url) in [
            (None, order.checkout_url()),
            (Some(channel.id), &channel_url),
        ] {
            stdout.clear();
            run(
                &order_cmd(EcardOrderSubcommand::Open(EcardOrderOpenArgs {
                    order_id: order.id().to_owned(),
                    channel_id: channel_id.clone(),
                })),
                &mut ctx,
            )
            .await
            .expect("checkout URL");
            let output: OrderCheckoutOutput =
                serde_json::from_str(&stdout.text()).expect("checkout");
            assert_eq!(output.order_id, order.id());
            assert_eq!(output.amount, order.amount());
            assert_eq!(output.channel_id, channel_id);
            assert_eq!(output.url, expected_url.as_str());
            assert!(!stderr.text().contains("test-order-payment-secret"));
        }

        stdout.clear();
        let missing_channel = run(
            &order_cmd(EcardOrderSubcommand::Open(EcardOrderOpenArgs {
                order_id: "ORD-20261127".to_owned(),
                channel_id: Some("9999".to_owned()),
            })),
            &mut ctx,
        )
        .await
        .expect_err("unknown channel must return exit code 7");
        assert_eq!(missing_channel.exit_code(), EXIT_NOT_FOUND);
        assert_eq!(stdout.bytes(), Vec::<u8>::new());
    }

    #[tokio::test]
    async fn order_open_preserves_checkout_url_in_tables_and_field_projection() {
        let order = make_test_recharge_order("ORD-URL", 50);
        let mut record = crate::vault::AccountRecord::new("202400000001");
        record.record_pending_order(order.clone());
        let command = order_cmd(EcardOrderSubcommand::Open(EcardOrderOpenArgs {
            order_id: order.id().to_owned(),
            channel_id: None,
        }));

        for format in [OutputFormat::Table, OutputFormat::Md, OutputFormat::Json] {
            let mut harness = TestHarness::new()
                .with_account_record(record.clone(), true)
                .with_format(format);
            if format == OutputFormat::Json {
                harness = harness.with_fields(["url"]);
            }
            let stdout = harness.stdout.clone();
            run(&command, &mut harness.context())
                .await
                .expect("checkout URL");
            let rendered = stdout.text();
            if format == OutputFormat::Json {
                let projected: Value = serde_json::from_str(&rendered).expect("URL projection");
                assert_eq!(projected, serde_json::json!({"url": order.checkout_url()}));
            } else {
                assert!(rendered.contains(order.id()));
                assert!(rendered.contains(order.checkout_url().as_str()));
            }
        }
    }

    #[tokio::test]
    async fn rooms_qualifies_four_level_cumulative_ids_and_resolves_short_room_names() {
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        harness.stub.configure(|state| {
            state.locations_map.insert(
                String::new(),
                Ok(BTreeMap::from([("101".to_owned(), "北校区".to_owned())])),
            );
            state.locations_map.insert(
                "101".to_owned(),
                Ok(BTreeMap::from([("102".to_owned(), "北区9号楼".to_owned())])),
            );
            state.locations_map.insert(
                "101-102".to_owned(),
                Ok(BTreeMap::from([("211".to_owned(), "2层".to_owned())])),
            );
            state.locations_map.insert(
                "101-102--211".to_owned(),
                Ok(BTreeMap::from([
                    ("101-102--211-101".to_owned(), "101房间".to_owned()),
                    ("102".to_owned(), "102房间".to_owned()),
                ])),
            );
            state.energy_account_result =
                Some(Ok(make_energy_account("101-102--211-101", None, 32.5)));
            state.balance_result = Some(Ok(Decimal::new(500, 2)));
        });
        let stdout = harness.stdout.clone();
        let mut ctx = harness.context();

        for (parent, expected_ids) in [
            ("", vec!["101"]),
            ("101", vec!["101-102"]),
            ("101-102", vec!["101-102--211"]),
            ("101-102--211", vec!["101-102--211-101", "101-102--211-102"]),
        ] {
            stdout.clear();
            run(
                &ecard_cmd(EcardSubcommand::Rooms(EcardRoomsArgs {
                    parent: parent.to_owned(),
                })),
                &mut ctx,
            )
            .await
            .expect("rooms query succeeds");
            let items: Vec<LocationItem> =
                serde_json::from_str(stdout.text().trim()).expect("valid locations json");
            let actual_ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
            assert_eq!(actual_ids, expected_ids);
        }

        // 四级房间名称反查同时兼容上游原始短 id。
        stdout.clear();
        run(
            &ecard_cmd(EcardSubcommand::RechargeEnergy(EcardRechargeEnergyArgs {
                room: Some("101-102--211-101".to_owned()),
                amount: Decimal::from(1),
                is_payment_password_stdin: false,
                is_save_payment_password: false,
                is_dry_run: true,
                is_confirmed: false,
            })),
            &mut ctx,
        )
        .await
        .expect("dry-run resolves short-id four-level room name");
        let output: EnergyRechargeOutput =
            serde_json::from_str(stdout.text().trim()).expect("valid recharge output");
        assert_eq!(
            output.room_name.as_deref(),
            Some("北校区北区9号楼2层101房间")
        );
    }

    #[test]
    fn build_bills_table_omits_transaction_ids_and_formats_refund_and_blank_fields() {
        let utc_time = "2026-11-27T03:30:15+00:00[UTC]".parse().unwrap();
        let spec = build_bills_table(&[Transaction {
            id: "2026112711301500001".to_owned(),
            time: utc_time,
            amount: Decimal::new(1850, 2),
            merchant_name: String::new(),
            summary: String::new(),
            is_refund: true,
        }]);
        assert_eq!(
            spec.rows[0],
            vec!["2026-11-27 11:30:15", "18.50 CNY", "-", "-", "退款"]
        );
    }
}
