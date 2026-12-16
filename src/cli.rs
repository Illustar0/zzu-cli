//! 命令行语法树、全局运行标志与跨模块输出数据结构。
//!
//! 本模块集中定义全部业务子命令、参数类型、动态补全挂钩与标准输出载荷，
//! 供各业务命令模块与 `zzu schema` 自省模块共同复用，确保命令行定义与 Schema 始终一致。

use std::{
    num::{NonZeroU32, NonZeroU64},
    path::PathBuf,
    str::FromStr,
};

use clap::{
    ArgAction, Args, Command, Parser, Subcommand, ValueEnum, ValueHint,
    builder::styling::{AnsiColor, Effects, Styles},
};
use clap_complete::engine::{ArgValueCandidates, ArgValueCompleter};
use jiff::{
    ZonedDateTime,
    civil::{Date, Time},
};
use rust_decimal::Decimal;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

mod time_schema {
    use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
    use std::borrow::Cow;

    macro_rules! formatted_string {
        ($name:ident, $id:literal, $format:literal) => {
            pub(super) struct $name;

            impl JsonSchema for $name {
                fn inline_schema() -> bool { true }
                fn schema_name() -> Cow<'static, str> { stringify!($name).into() }
                fn schema_id() -> Cow<'static, str> { $id.into() }
                fn json_schema(_: &mut SchemaGenerator) -> Schema {
                    json_schema!({"type": "string", "format": $format})
                }
            }
        };
    }

    formatted_string!(Time, "jiff::civil::Time", "partial-time");
    formatted_string!(Date, "jiff::civil::Date", "date");
    formatted_string!(ZonedDateTime, "jiff::ZonedDateTime", "zoned-date-time");
}

const STYLES: Styles = Styles::styled()
    .header(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .usage(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .literal(AnsiColor::Cyan.on_default().effects(Effects::BOLD))
    .placeholder(AnsiColor::Cyan.on_default());

const OUTPUT_OPTIONS_HEADING: &str = "Output options";
const GLOBAL_OPTIONS_HEADING: &str = "Global options";
const HELP_SUBCOMMAND_ABOUT: &str = "Display documentation for a command";

macro_rules! help_hint {
    ($path:literal) => {
        concat!("Use `zzu help ", $path, "` for more details.")
    };
}

macro_rules! examples {
    ($commands:literal) => {
        concat!(
            "Examples:\n  zzu ",
            $commands,
            "\n\n反馈  ",
            env!("CARGO_PKG_REPOSITORY"),
            "/issues"
        )
    };
}

const CLI_AFTER_LONG_HELP: &str = "\
动态补全：
  将下方命令写入对应 Shell 的启动配置文件即可启用实时补全（以 Zsh 为例）：
    source <(COMPLETE=zsh zzu)
  支持 bash、zsh、fish、elvish 与 powershell 五种 Shell。";

/// 构建完整命令树并统一内置 `help` 子命令说明文案。
#[must_use]
pub(crate) fn build_command(mut command: Command) -> Command {
    fn sync_help_about(command: Command) -> Command {
        command.mut_subcommands(|sub| {
            let sub = if sub.get_name() == "help" {
                sub.about(HELP_SUBCOMMAND_ABOUT)
            } else {
                sub
            };
            sync_help_about(sub)
        })
    }

    command.build();
    sync_help_about(command)
}

/// 郑州大学校园服务双模态命令行工具。
#[derive(Debug, Clone, Parser)]
#[command(
    name = "zzu",
    version,
    about = "An extremely fast CLI for Zhengzhou University.",
    after_help = "Use `zzu help` for more details.",
    after_long_help = format!("{}\n\n{CLI_AFTER_LONG_HELP}", examples!("auth login --trust-device\n  zzu eas timetable --today\n  zzu schema mail list")),
    styles = STYLES,
    disable_help_flag = true,
    disable_version_flag = true
)]
pub(crate) struct Cli {
    /// 业务领域子命令。
    #[command(subcommand)]
    pub(crate) command: Commands,

    /// 全局参数，下放至全部子命令。
    #[command(flatten)]
    pub(crate) global: GlobalArgs,

    /// Display the zzu version
    #[arg(
        short = 'V',
        long = "version",
        action = ArgAction::Version,
        help_heading = GLOBAL_OPTIONS_HEADING
    )]
    pub(crate) version: (),
}

/// 所有子命令共享的全局运行标志。
///
/// 所有布尔字段统一使用正向断言前缀，并通过 `#[arg(long = "...")]` 绑定标准命令行标志名。
#[derive(Debug, Clone, Default, Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct GlobalArgs {
    /// 输出格式（环境变量 `ZZU_FORMAT`）；省略时按 `stdout` 是否为交互终端自动选择 `table` 或 `json`。
    #[arg(
        long = "format",
        short = 'f',
        global = true,
        value_enum,
        help_heading = OUTPUT_OPTIONS_HEADING,
        add = ArgValueCandidates::new(crate::completions::output_format_candidates)
    )]
    pub(crate) format: Vec<OutputFormat>,

    /// 强制使用紧凑 UTF-8 JSON 输出（等价于 `--format json`）。
    #[arg(long = "json", global = true, help_heading = OUTPUT_OPTIONS_HEADING)]
    pub(crate) is_json: bool,

    /// 输出无表头的 TSV 或裸链接。
    #[arg(long = "plain", global = true, help_heading = OUTPUT_OPTIONS_HEADING)]
    pub(crate) is_plain: bool,

    /// 仅支持 JSON 和 NDJSON，默认切到 JSON。按逗号分隔的点路径裁剪字段（如 `uid,name` 或 `items.subject,totalItems`）。
    #[arg(
        long = "fields",
        global = true,
        value_delimiter = ',',
        value_hint = ValueHint::Other,
        help_heading = OUTPUT_OPTIONS_HEADING,
        add = ArgValueCandidates::new(crate::completions::fields_candidates)
    )]
    pub(crate) fields: Vec<String>,

    /// 指定操作的账号（学号或工号）；省略时使用默认账号。
    #[arg(
        long = "account",
        short = 'a',
        global = true,
        env = "ZZU_ACCOUNT",
        value_hint = ValueHint::Other,
        help_heading = GLOBAL_OPTIONS_HEADING,
        add = ArgValueCandidates::new(crate::completions::account_candidates)
    )]
    pub(crate) account: Option<String>,

    /// 禁用交互提问与确认提示；缺少输入或确认时返回退出码 2。
    #[arg(
        long = "no-input",
        global = true,
        env = "ZZU_NO_INPUT",
        action = ArgAction::SetTrue,
        help_heading = GLOBAL_OPTIONS_HEADING,
        value_parser = clap::builder::ValueParser::new(|raw: &str| Ok::<_, std::convert::Infallible>(parse_env_flag(raw)))
    )]
    pub(crate) is_no_input: bool,

    /// 单次远端 SDK 操作超时（毫秒，正整数，默认 15000）。全校空教室并发分页共享该预算。
    #[arg(
        long = "timeout-ms",
        global = true,
        env = "ZZU_TIMEOUT_MS",
        value_hint = ValueHint::Other,
        help_heading = GLOBAL_OPTIONS_HEADING
    )]
    pub(crate) timeout_ms: Option<NonZeroU64>,

    /// 覆盖配置与状态根目录路径。
    #[arg(
        long = "config-dir",
        global = true,
        env = "ZZU_CONFIG_DIR",
        value_hint = ValueHint::DirPath,
        help_heading = GLOBAL_OPTIONS_HEADING
    )]
    pub(crate) config_dir: Option<PathBuf>,

    /// 禁用终端彩色输出。
    #[arg(long = "no-color", global = true, help_heading = GLOBAL_OPTIONS_HEADING)]
    pub(crate) is_no_color: bool,

    /// Display the concise help for this command
    #[arg(
        short = 'h',
        long = "help",
        global = true,
        action = ArgAction::HelpShort,
        help_heading = GLOBAL_OPTIONS_HEADING
    )]
    pub(crate) help: (),
}

pub(crate) fn parse_env_flag(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
}

/// 支持的标准输出格式。
#[derive(Debug, Clone, Copy, Eq, PartialEq, ValueEnum, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OutputFormat {
    /// 终端自适应对齐表格。
    Table,
    /// 单行 TSV。
    Plain,
    /// 紧凑 UTF-8 JSON。
    Json,
    /// 顶层数组逐元素一行，其他值（含分页对象）整体一行。
    Ndjson,
    /// GitHub Flavored Markdown 表格。
    Md,
    /// RFC 5545 iCalendar 日历文本（仅限 `eas timetable`）。
    Ics,
}

/// 本地认证令牌的寿命评估状态。
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TokenState {
    /// 令牌尚有超过 15 分钟剩余有效期，可直接本地复用。
    Valid,
    /// 令牌尚未过期，但剩余寿命不超过 15 分钟，复用前须重新登录。
    ExpiringSoon,
    /// 令牌已超过有效期。
    Expired,
    /// 本地尚未缓存令牌。
    Missing,
}

/// 顶层业务领域子命令。
#[derive(Debug, Clone, Subcommand)]
pub(crate) enum Commands {
    /// 统一身份认证、凭据保险库与单点登录管理。
    Auth(AuthCommand),
    /// 本科教务系统查询（学期、课表、成绩单、考试、培养方案、空教室）。
    Eas(EasCommand),
    /// 校园卡与宿舍电控服务（余额、流水、电费查询与充值、收银台订单）。
    Ecard(EcardCommand),
    /// 校园邮箱未读数、收件箱摘要与网页版直连。
    Mail(MailCommand),
    /// 校园网自助服务在线终端查看与强制下线管理。
    Net(NetCommand),
    /// 导出任意子命令的入参与出参 JSON Schema。
    Schema(SchemaArgs),
}

/// 通用分页查询参数。
#[derive(Debug, Clone, Args)]
pub(crate) struct PaginationArgs {
    /// 页码（从 1 开始，默认 1）。
    #[arg(long = "page", default_value_t = 1, value_hint = ValueHint::Other)]
    pub(crate) page: u32,

    /// 每页条数（省略时使用领域默认值）。
    #[arg(long = "page-size", value_hint = ValueHint::Other)]
    pub(crate) page_size: Option<u32>,
}

// ---------------------------------------------------------------------------
// 认证域命令树（zzu auth）
// ---------------------------------------------------------------------------

/// `zzu auth` 顶层命令包装。
#[derive(Debug, Clone, Args)]
#[command(
    after_help = help_hint!("auth"),
    after_long_help = examples!("auth login --trust-device\n  zzu auth status")
)]
pub(crate) struct AuthCommand {
    /// 认证域具体子命令。
    #[command(subcommand)]
    pub(crate) subcommand: AuthSubcommand,
}

/// 认证与保险库子命令集合。
#[derive(Debug, Clone, Subcommand)]
pub(crate) enum AuthSubcommand {
    /// 登录统一身份认证账号，默认以明文保存会话凭据和 CAS 密码。
    #[command(
        after_help = help_hint!("auth login"),
        after_long_help = examples!("auth login --account <UID> --trust-device\n  zzu auth login --no-save-password")
    )]
    Login(AuthLoginArgs),
    /// 使用保险库已存密码显式重新登录并刷新令牌。
    Relogin(AuthReloginArgs),
    /// 查看本地保存的账号配置与令牌有效期。
    Status,
    /// 查询当前登录账号的个人身份信息。
    Whoami,
    /// 分页查询账号历史登录设备与免 MFA 信任状态。
    Devices(PaginationArgs),
    /// 设置或撤销指定设备的免 MFA 信任状态。
    Trust(AuthTrustArgs),
    /// 获取目标业务系统的完整单点登录 URL。
    Sso(AuthSsoArgs),
    /// 清除当前账号的本地登录令牌。仅在使用 --purge 永久删除账号记录时需要确认。
    Logout(AuthLogoutArgs),
}

/// `zzu auth login` 入参。
///
/// 密码通过交互输入、`--password-stdin` 或 `ZZU_PASSWORD_FILE` 读取，避免命令行参数泄露。
#[derive(Debug, Clone, Default, Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct AuthLoginArgs {
    /// 从标准输入读取单行 CAS 密码（仅去除末尾换行符）。
    #[arg(long = "password-stdin")]
    pub(crate) is_password_stdin: bool,

    /// 启用令牌过期时的自动密码重登。
    #[arg(long = "auto-relogin", conflicts_with = "is_no_auto_relogin")]
    pub(crate) is_auto_relogin: bool,

    /// 禁用自动密码重登，防止挤掉手机端登录态。
    #[arg(long = "no-auto-relogin", conflicts_with = "is_auto_relogin")]
    pub(crate) is_no_auto_relogin: bool,

    /// 登录成功后将当前设备设为免 MFA 受信任设备。
    #[arg(long = "trust-device", conflicts_with = "is_no_trust_device")]
    pub(crate) is_trust_device: bool,

    /// 登录时不信任当前设备，并在短信验证后跳过信任询问。
    #[arg(long = "no-trust-device", conflicts_with = "is_trust_device")]
    pub(crate) is_no_trust_device: bool,

    /// 不保存 CAS 密码，清除该账号已保存的 CAS 密码并关闭自动重登。
    #[arg(long = "no-save-password", conflicts_with = "is_auto_relogin")]
    pub(crate) is_no_save_password: bool,

    /// 将本次登录的账号设为默认账号。
    #[arg(long = "set-default")]
    pub(crate) is_set_default: bool,
}

/// `zzu auth relogin` 入参。
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct AuthReloginArgs {
    /// 重登后开启该账号的自动重登开关。
    #[arg(long = "auto-relogin", conflicts_with = "is_no_auto_relogin")]
    pub(crate) is_auto_relogin: bool,

    /// 重登后关闭该账号的自动重登开关。
    #[arg(long = "no-auto-relogin", conflicts_with = "is_auto_relogin")]
    pub(crate) is_no_auto_relogin: bool,

    /// 重登成功后将当前设备设为受信任设备。
    #[arg(long = "trust-device")]
    pub(crate) is_trust_device: bool,
}

/// `zzu auth trust` 入参。
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct AuthTrustArgs {
    /// 目标设备标识；省略时使用当前账号本地保存的 `deviceId`。
    #[arg(long = "device-id", value_hint = ValueHint::Other)]
    pub(crate) device_id: Option<String>,

    /// 撤销目标设备的免 MFA 信任状态。
    #[arg(long = "revoke")]
    pub(crate) is_revoke: bool,

    /// 仅预演操作并输出目标设备，不向远端发起变更。
    #[arg(long = "dry-run")]
    pub(crate) is_dry_run: bool,
}

/// 单点登录目标业务系统枚举。
#[derive(Debug, Clone, Copy, Eq, PartialEq, ValueEnum, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SsoTarget {
    /// 校园邮箱系统。
    #[value(name = "email")]
    Email,
    /// 图书馆门户系统。
    #[value(name = "library")]
    Library,
    /// 图书馆空间预约系统。
    #[value(name = "library_reservation", alias = "library-reservation")]
    LibraryReservation,
    /// 体育场馆预约系统。
    #[value(name = "sports_venue_reservation", alias = "sports-venue-reservation")]
    SportsVenueReservation,
    /// 数字后勤平台。
    #[value(name = "digital_logistics", alias = "digital-logistics")]
    DigitalLogistics,
    /// 网上办事大厅。
    #[value(name = "online_service_hall", alias = "online-service-hall")]
    OnlineServiceHall,
    /// 学生请假系统。
    #[value(name = "leave")]
    Leave,
    /// 校长信箱系统。
    #[value(name = "president_mailbox", alias = "president-mailbox")]
    PresidentMailbox,
    /// 校园卡（一卡通）系统。
    #[value(name = "ecard")]
    Ecard,
    /// 本科教务系统（须配合 `--eas-app` 指定子应用）。
    #[value(name = "eas")]
    Eas,
}

/// 本科教务系统单点登录子应用目标。
#[derive(Debug, Clone, Copy, Eq, PartialEq, ValueEnum, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EasAppTarget {
    /// 学籍信息查询。
    #[value(name = "student_status", alias = "student-status")]
    StudentStatus,
    /// 培养方案完成情况。
    #[value(name = "program_completion", alias = "program-completion")]
    ProgramCompletion,
    /// 考试查询。
    #[value(name = "exams")]
    Exams,
    /// 学业预警查询。
    #[value(name = "academic_warnings", alias = "academic-warnings")]
    AcademicWarnings,
    /// 成绩查询。
    #[value(name = "grades")]
    Grades,
    /// 课表查询。
    #[value(name = "timetable")]
    Timetable,
    /// 全校开课查询。
    #[value(name = "course_offerings", alias = "course-offerings")]
    CourseOfferings,
    /// 校历查询。
    #[value(name = "school_calendar", alias = "school-calendar")]
    SchoolCalendar,
    /// 空闲教室查询。
    #[value(name = "available_classrooms", alias = "available-classrooms")]
    AvailableClassrooms,
    /// 教室课表查询。
    #[value(name = "classroom_timetable", alias = "classroom-timetable")]
    ClassroomTimetable,
}

impl EasAppTarget {
    /// 转换为上游 [`zzu::auth::UndergradEasService`] 枚举值。
    #[must_use]
    pub(crate) const fn to_zzu(self) -> zzu::auth::UndergradEasService {
        match self {
            Self::StudentStatus => zzu::auth::UndergradEasService::StudentStatus,
            Self::ProgramCompletion => zzu::auth::UndergradEasService::ProgramCompletion,
            Self::Exams => zzu::auth::UndergradEasService::Exams,
            Self::AcademicWarnings => zzu::auth::UndergradEasService::AcademicWarnings,
            Self::Grades => zzu::auth::UndergradEasService::Grades,
            Self::Timetable => zzu::auth::UndergradEasService::Timetable,
            Self::CourseOfferings => zzu::auth::UndergradEasService::CourseOfferings,
            Self::SchoolCalendar => zzu::auth::UndergradEasService::SchoolCalendar,
            Self::AvailableClassrooms => zzu::auth::UndergradEasService::AvailableClassrooms,
            Self::ClassroomTimetable => zzu::auth::UndergradEasService::ClassroomTimetable,
        }
    }
}

/// `zzu auth sso` 入参。
#[derive(Debug, Clone, Args)]
pub(crate) struct AuthSsoArgs {
    /// 目标单点登录业务系统。
    #[arg(value_enum)]
    pub(crate) service: SsoTarget,

    /// 当 `service` 为 `eas` 时必填的教务前端子应用。
    #[arg(long = "eas-app", value_enum)]
    pub(crate) eas_app: Option<EasAppTarget>,
}

/// `zzu auth logout` 入参。
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct AuthLogoutArgs {
    /// 同时从保险库抹除该账号保存的密码、支付密码与默认房间等全部记录。
    #[arg(long = "purge")]
    pub(crate) is_purge: bool,

    /// 仅预演登出范围，不修改保险库文件。
    #[arg(long = "dry-run")]
    pub(crate) is_dry_run: bool,

    /// 跳过 `--purge` 永久删除账号记录前的确认提示。
    #[arg(long = "yes", short = 'y')]
    pub(crate) is_confirmed: bool,
}

// ---------------------------------------------------------------------------
// 本科教务域命令树（zzu eas）
// ---------------------------------------------------------------------------

/// `zzu eas` 顶层命令包装。
#[derive(Debug, Clone, Args)]
#[command(
    after_help = help_hint!("eas"),
    after_long_help = examples!("eas timetable --today\n  zzu eas grades")
)]
pub(crate) struct EasCommand {
    /// 教务域具体子命令。
    #[command(subcommand)]
    pub(crate) subcommand: EasSubcommand,
}

/// 本科教务子命令集合。
#[derive(Debug, Clone, Subcommand)]
pub(crate) enum EasSubcommand {
    /// 查询当前学期元数据与本地换算的今日教学周。
    CurrentSemester,
    /// 查询学生可见的全部学期列表。
    Semesters,
    /// 查询学期课表，支持按日/按周切片与 iCalendar（`.ics`）导出。
    #[command(
        after_help = help_hint!("eas timetable"),
        after_long_help = examples!("eas timetable --today\n  zzu eas timetable --full -f ics -o semester.ics")
    )]
    Timetable(EasTimetableArgs),
    /// 查询全部课程成绩单与累计专业绩点排名。
    #[command(visible_alias = "transcript")]
    Grades(EasGradesArgs),
    /// 查询当前尚未结束的待考安排。
    Exams,
    /// 查询各培养类别下的培养方案完成进度。
    #[command(visible_alias = "completion")]
    Plan(EasPlanArgs),
    /// 查询教室占用筛选参照目录（校区、教学楼、教室类型、楼层与作息）。
    ClassroomCatalog,
    /// 查询教室占用情况并在本地筛选空闲教室，默认查询全校。
    #[command(
        after_help = help_hint!("eas classrooms"),
        after_long_help = examples!("eas classrooms --campus 主校区 --building 北1 --free-units 1-2\n  zzu eas classrooms --input-json @query.json")
    )]
    Classrooms(EasClassroomsArgs),
}

/// 教学周选择器（支持 `"current"` 或从 `1` 开始的正整数周次）。
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WeekSelector {
    /// 当前公历日期对应的教学周。
    Current,
    /// 指定的教学周序号（从 `1` 开始）。
    Number(NonZeroU32),
}

impl FromStr for WeekSelector {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let trimmed = text.trim();
        if trimmed.eq_ignore_ascii_case("current") {
            return Ok(Self::Current);
        }
        trimmed
            .parse::<NonZeroU32>()
            .map(Self::Number)
            .map_err(|_| "教学周仅支持 \"current\" 或正整数（如 1、5）".to_owned())
    }
}

/// 节次闭区间筛选条件（如 `3` 或 `1-2`）。
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct UnitRangeSpec {
    /// 起始节次（含，从 `1` 开始）。
    pub(crate) start: u32,
    /// 结束节次（含，大于或等于 `start`）。
    pub(crate) end: u32,
}

impl FromStr for UnitRangeSpec {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let trimmed = text.trim();
        let (start, end) = if let Some((left, right)) = trimmed.split_once('-') {
            let start = left
                .trim()
                .parse::<u32>()
                .map_err(|_| "节次范围起始值必须为正整数".to_owned())?;
            let end = right
                .trim()
                .parse::<u32>()
                .map_err(|_| "节次范围结束值必须为正整数".to_owned())?;
            (start, end)
        } else {
            let unit = trimmed
                .parse::<u32>()
                .map_err(|_| "节次必须为正整数或区间（如 3 或 1-2）".to_owned())?;
            (unit, unit)
        };
        if start == 0 || end < start {
            return Err("节次范围必须从 1 开始，且结束节次须大于或等于起始节次".to_owned());
        }
        Ok(Self { start, end })
    }
}

/// 当日时钟时间区间筛选条件（如 `08:00-09:40`）。
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TimeRangeSpec {
    /// 区间开始时间。
    #[schemars(with = "time_schema::Time")]
    pub(crate) start: Time,
    /// 区间结束时间（须晚于 `start`）。
    #[schemars(with = "time_schema::Time")]
    pub(crate) end: Time,
}

impl FromStr for TimeRangeSpec {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (left, right) = text
            .trim()
            .split_once('-')
            .ok_or_else(|| "时间区间格式应为 HH:MM-HH:MM（如 08:00-09:40）".to_owned())?;
        let start = left
            .trim()
            .parse::<Time>()
            .map_err(|_| "开始时间格式应为 HH:MM（如 08:00）".to_owned())?;
        let end = right
            .trim()
            .parse::<Time>()
            .map_err(|_| "结束时间格式应为 HH:MM（如 09:40）".to_owned())?;
        if start >= end {
            return Err("时间区间的开始时间必须早于结束时间".to_owned());
        }
        Ok(Self { start, end })
    }
}

/// `zzu eas timetable` 入参。
#[derive(Debug, Clone, Default, Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct EasTimetableArgs {
    /// 将课表写入文件，- 表示标准输出。
    #[arg(short = 'o', long = "output", value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub(crate) output_file: Option<PathBuf>,
    /// 指定学期 ID；省略时使用当前学期。
    #[arg(long = "semester-id", value_hint = ValueHint::Other)]
    pub(crate) semester_id: Option<i64>,

    /// 排除独立实验系统排课。
    #[arg(long = "no-experiments")]
    pub(crate) is_no_experiments: bool,

    /// 仅保留今日（`Asia/Shanghai`）的排课场次。
    #[arg(long = "today", group = "timetable_slice")]
    pub(crate) is_today: bool,

    /// 仅保留明日（`Asia/Shanghai`）的排课场次。
    #[arg(long = "tomorrow", group = "timetable_slice")]
    pub(crate) is_tomorrow: bool,

    /// 仅保留指定公历日期（`YYYY-MM-DD`）的排课场次。
    #[arg(long = "date", group = "timetable_slice", value_hint = ValueHint::Other)]
    pub(crate) date: Option<Date>,

    /// 仅保留指定教学周（`current` 或正整数）的排课场次。
    #[arg(
        long = "week",
        group = "timetable_slice",
        value_hint = ValueHint::Other,
        add = ArgValueCandidates::new(crate::completions::week_candidates)
    )]
    pub(crate) week: Option<WeekSelector>,

    /// 显式输出整学期完整课表，不按日或按周裁剪。
    #[arg(long = "full", group = "timetable_slice")]
    pub(crate) is_full: bool,

    /// 导出 iCalendar 时的课前提醒分钟数，可多次指定或用逗号分隔。
    #[arg(
        long = "alarm-minutes",
        value_delimiter = ',',
        value_hint = ValueHint::Other
    )]
    pub(crate) alarm_minutes: Vec<u32>,

    /// 导出 iCalendar 时的自定义日历名称。
    #[arg(long = "calendar-name", value_hint = ValueHint::Other)]
    pub(crate) calendar_name: Option<String>,
}

/// `zzu eas grades` 入参。
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct EasGradesArgs {
    /// 仅过滤指定学期的课程成绩（保留顶层绩点与排名）。
    #[arg(long = "semester-id", value_hint = ValueHint::Other)]
    pub(crate) semester_id: Option<i64>,
}

/// `zzu eas plan` 入参。
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct EasPlanArgs {
    /// 展开培养方案各模块课程与计划外课程明细（默认显示模块汇总视图）。
    #[arg(long = "courses")]
    pub(crate) is_courses_shown: bool,
}

/// `zzu eas classrooms` 入参。
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct EasClassroomsArgs {
    /// 查询公历日期（`YYYY-MM-DD`，默认上海时区今日）。
    #[arg(long = "date", value_hint = ValueHint::Other)]
    pub(crate) date: Option<Date>,

    /// 按校区 ID 筛选。
    #[arg(long = "campus-id", value_hint = ValueHint::Other)]
    pub(crate) campus_id: Option<i64>,

    /// 按校区中文名称筛选（如 `"主校区"`）。
    #[arg(
        long = "campus",
        value_hint = ValueHint::Other,
        add = ArgValueCandidates::new(crate::completions::campus_candidates)
    )]
    pub(crate) campus: Option<String>,

    /// 按教学楼 ID 列表筛选。
    #[arg(
        long = "building-id",
        value_delimiter = ',',
        value_hint = ValueHint::Other
    )]
    pub(crate) building_ids: Vec<i64>,

    /// 按教学楼中文名称筛选（可多次传入，如 `--building 北1`）。
    #[arg(long = "building", value_hint = ValueHint::Other)]
    pub(crate) buildings: Vec<String>,

    /// 按教室类型 ID 列表筛选。
    #[arg(
        long = "room-type-id",
        value_delimiter = ',',
        value_hint = ValueHint::Other
    )]
    pub(crate) room_type_ids: Vec<i64>,

    /// 按楼层列表筛选。
    #[arg(long = "floor", value_delimiter = ',', value_hint = ValueHint::Other)]
    pub(crate) floors: Vec<i32>,

    /// 最小座位数下限。
    #[arg(long = "min-seats", value_hint = ValueHint::Other)]
    pub(crate) min_seats: Option<u32>,

    /// 最大座位数上限。
    #[arg(long = "max-seats", value_hint = ValueHint::Other)]
    pub(crate) max_seats: Option<u32>,

    /// 单页模式页码（从 1 开始）；省略时拉取全部匹配分页。本地空闲过滤后 totalItems 仅统计该页匹配项，page 和 totalPages 均为 1。
    #[arg(long = "page", value_hint = ValueHint::Other)]
    pub(crate) page: Option<u32>,

    /// 单页条数（默认 44）。
    #[arg(long = "page-size", value_hint = ValueHint::Other)]
    pub(crate) page_size: Option<u32>,

    /// 全量拉取时的最大并发分页请求数（默认 8）。
    #[arg(long = "concurrency", value_hint = ValueHint::Other)]
    pub(crate) concurrency: Option<usize>,

    /// 本地按标准作息节次区间筛选空闲教室（如 `1-2` 或 `3`）。
    #[arg(
        long = "free-units",
        value_hint = ValueHint::Other,
        add = ArgValueCandidates::new(crate::completions::free_units_candidates)
    )]
    pub(crate) free_units: Option<UnitRangeSpec>,

    /// 本地按时钟时间区间筛选空闲教室（如 `08:00-09:40`）。
    #[arg(long = "free-between", value_hint = ValueHint::Other)]
    pub(crate) free_between: Option<TimeRangeSpec>,

    /// 通过内联 JSON、`@文件路径` 或 `-`（标准输入）提供查询参数。
    #[arg(
        long = "input-json",
        value_hint = ValueHint::Other,
        add = ArgValueCompleter::new(crate::completions::complete_input_json)
    )]
    pub(crate) input_json: Option<String>,
}

/// `zzu eas classrooms --input-json` 严格反序列化载荷。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ClassroomsQueryInput {
    /// 查询公历日期（`YYYY-MM-DD`）。
    #[serde(default)]
    #[schemars(with = "Option<time_schema::Date>")]
    pub(crate) date: Option<Date>,
    /// 校区 ID。
    #[serde(default)]
    pub(crate) campus_id: Option<i64>,
    /// 校区中文名称（如 `"主校区"`）。
    #[serde(default)]
    pub(crate) campus: Option<String>,
    /// 教学楼 ID 列表。
    #[serde(default)]
    pub(crate) building_ids: Vec<i64>,
    /// 教学楼中文名称列表（如 `["北1"]`）。
    #[serde(default)]
    pub(crate) buildings: Vec<String>,
    /// 教室类型 ID 列表。
    #[serde(default)]
    pub(crate) room_type_ids: Vec<i64>,
    /// 楼层列表。
    #[serde(default)]
    pub(crate) floors: Vec<i32>,
    /// 最小座位数。
    #[serde(default)]
    pub(crate) min_seats: Option<u32>,
    /// 最大座位数。
    #[serde(default)]
    pub(crate) max_seats: Option<u32>,
    /// 页码（从 1 开始）。
    #[serde(default)]
    pub(crate) page: Option<u32>,
    /// 每页条数。
    #[serde(default)]
    pub(crate) page_size: Option<u32>,
    /// 并发拉取数。
    #[serde(default)]
    pub(crate) concurrency: Option<usize>,
    /// 空闲节次区间文本（如 `"1-2"`）。
    #[serde(default)]
    pub(crate) free_units: Option<String>,
    /// 空闲时钟区间文本（如 `"08:00-09:40"`）。
    #[serde(default)]
    pub(crate) free_between: Option<String>,
}

// ---------------------------------------------------------------------------
// 校园卡与电控域命令树（zzu ecard）
// ---------------------------------------------------------------------------

/// `zzu ecard` 顶层命令包装。
#[derive(Debug, Clone, Args)]
#[command(
    after_help = help_hint!("ecard"),
    after_long_help = examples!("ecard balance\n  zzu ecard bills --today")
)]
pub(crate) struct EcardCommand {
    /// 校园卡域具体子命令。
    #[command(subcommand)]
    pub(crate) subcommand: EcardSubcommand,
}

/// 校园卡与宿舍电控子命令集合。
#[derive(Debug, Clone, Subcommand)]
pub(crate) enum EcardSubcommand {
    /// 查询校园卡账户余额。
    Balance,
    /// 分页查询校园卡消费、充值与补助流水。
    #[command(visible_alias = "transactions")]
    Bills(EcardBillsArgs),
    /// 按层级只读检索电控区域、楼栋、楼层与房间目录。
    #[command(visible_alias = "locations")]
    Rooms(EcardRoomsArgs),
    /// 校验并保存当前账号的本地默认宿舍房间号。
    SetRoom(EcardSetRoomArgs),
    /// 查询指定宿舍或默认宿舍的电控账户详情。
    Energy(EcardEnergyArgs),
    /// 使用校园卡余额为宿舍房间充值电费（需支付密码与确认护栏）。
    #[command(
        after_help = help_hint!("ecard recharge-energy"),
        after_long_help = examples!("ecard recharge-energy --room 101-102--211-101 --amount 20 --dry-run")
    )]
    RechargeEnergy(EcardRechargeEnergyArgs),
    /// 校园卡网页收银台充值订单管理。
    Order(EcardOrderCommand),
}

/// 校园卡流水类别 CLI 枚举。
#[derive(Debug, Clone, Copy, Eq, PartialEq, ValueEnum, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CliTransactionKind {
    /// 消费扣款。
    Consumption,
    /// 充值入账。
    Recharge,
    /// 补助发放。
    Subsidy,
}

impl CliTransactionKind {
    /// 转换为上游 [`zzu::ecard::TransactionKind`]。
    #[must_use]
    pub(crate) const fn to_zzu(self) -> zzu::ecard::TransactionKind {
        match self {
            Self::Consumption => zzu::ecard::TransactionKind::Consumption,
            Self::Recharge => zzu::ecard::TransactionKind::Recharge,
            Self::Subsidy => zzu::ecard::TransactionKind::Subsidy,
        }
    }
}

/// `zzu ecard bills` 入参。
#[derive(Debug, Clone, Args)]
pub(crate) struct EcardBillsArgs {
    /// 仅查询上海时区今日流水。
    #[arg(long = "today", conflicts_with_all = ["days", "start_date", "end_date"])]
    pub(crate) is_today: bool,

    /// 查询含今日在内的最近 N 天流水（未传日期与 `--today` 时默认 7 天）。
    #[arg(
        long = "days",
        conflicts_with_all = ["start_date", "end_date"],
        value_hint = ValueHint::Other
    )]
    pub(crate) days: Option<u32>,

    /// 查询起始公历日期（`YYYY-MM-DD`，含当日）。
    #[arg(long = "start-date", value_hint = ValueHint::Other)]
    pub(crate) start_date: Option<Date>,

    /// 查询截止公历日期（`YYYY-MM-DD`，含当日）。
    #[arg(long = "end-date", value_hint = ValueHint::Other)]
    pub(crate) end_date: Option<Date>,

    /// 按交易类别筛选（`consumption` / `recharge` / `subsidy`）。
    #[arg(long = "kind", value_enum)]
    pub(crate) kind: Option<CliTransactionKind>,

    /// 页码（从 1 开始，默认 1）。
    #[arg(long = "page", default_value_t = 1, value_hint = ValueHint::Other)]
    pub(crate) page: u32,

    /// 每页条数（默认 30）。
    #[arg(long = "page-size", value_hint = ValueHint::Other)]
    pub(crate) page_size: Option<u32>,
}

/// `zzu ecard rooms` 入参。
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct EcardRoomsArgs {
    /// 上级位置编码：空字符串、`area`、`area-building` 或 `area-building--level`。
    #[arg(long = "parent", default_value = "", value_hint = ValueHint::Other)]
    pub(crate) parent: String,
}

/// `zzu ecard set-room` 入参。
#[derive(Debug, Clone, Args)]
pub(crate) struct EcardSetRoomArgs {
    /// 四段宿舍房间号，格式为 `area-building--level-room`。
    #[arg(value_hint = ValueHint::Other)]
    pub(crate) room: String,
}

/// `zzu ecard energy` 入参。
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct EcardEnergyArgs {
    /// 指定宿舍房间号（`area-building--level-room`）；省略时依次取本地默认房间与远端默认房间。
    #[arg(long = "room", value_hint = ValueHint::Other)]
    pub(crate) room: Option<String>,
}

/// `zzu ecard recharge-energy` 入参。
///
/// 支付密码通过标准输入、密码文件、本地凭据库或交互掩码读取，避免命令行参数泄露。
#[derive(Debug, Clone, Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct EcardRechargeEnergyArgs {
    /// 目标宿舍房间号；省略时使用默认宿舍房间。
    #[arg(long = "room", value_hint = ValueHint::Other)]
    pub(crate) room: Option<String>,

    /// 充值金额（元），须大于 0，最多精确到分。
    #[arg(
        long = "amount",
        value_parser = Decimal::from_str_exact,
        allow_negative_numbers = true,
        value_hint = ValueHint::Other,
        add = ArgValueCandidates::new(crate::completions::recharge_amount_candidates)
    )]
    pub(crate) amount: Decimal,

    /// 从标准输入读取 6 位校园卡支付密码。
    #[arg(long = "payment-password-stdin")]
    pub(crate) is_payment_password_stdin: bool,

    /// 充值成功后将支付密码保存至保险库。
    #[arg(long = "save-payment-password")]
    pub(crate) is_save_payment_password: bool,

    /// 仅预演核对房间名称、剩余电量与余额，不发起扣款。
    #[arg(long = "dry-run")]
    pub(crate) is_dry_run: bool,

    /// 跳过正式扣款前的交互确认提示。
    #[arg(long = "yes", short = 'y')]
    pub(crate) is_confirmed: bool,
}

/// `zzu ecard order` 嵌套命令包装。
#[derive(Debug, Clone, Args)]
#[command(
    after_help = help_hint!("ecard order"),
    after_long_help = examples!("ecard order config\n  zzu ecard order create --amount 50 --dry-run")
)]
pub(crate) struct EcardOrderCommand {
    /// 订单子命令。
    #[command(subcommand)]
    pub(crate) subcommand: EcardOrderSubcommand,
}

/// 校园卡收银台充值订单子命令集合。
#[derive(Debug, Clone, Subcommand)]
pub(crate) enum EcardOrderSubcommand {
    /// 查询可选充值面额与网页收银台开放状态。
    Config,
    /// 创建未支付的校园卡网页充值订单并缓存至本地保险库，不扣款。
    Create(EcardOrderCreateArgs),
    /// 查询指定订单可用的学校收银台支付渠道。
    Channels(EcardOrderChannelsArgs),
    /// 获取指定订单的学校收银台完整跳转 URL。
    Open(EcardOrderOpenArgs),
}

/// `zzu ecard order create` 入参。
#[derive(Debug, Clone, Args)]
pub(crate) struct EcardOrderCreateArgs {
    /// 充值金额（元），须大于 0，最多精确到分。
    #[arg(
        long = "amount",
        value_parser = Decimal::from_str_exact,
        allow_negative_numbers = true,
        value_hint = ValueHint::Other,
        add = ArgValueCandidates::new(crate::completions::recharge_amount_candidates)
    )]
    pub(crate) amount: Decimal,

    /// 仅预演校验收银台状态与金额，不创建订单。
    #[arg(long = "dry-run")]
    pub(crate) is_dry_run: bool,
}

/// `zzu ecard order channels` 入参。
#[derive(Debug, Clone, Args)]
pub(crate) struct EcardOrderChannelsArgs {
    /// 已创建的学校收银台订单流水号。
    #[arg(long = "order-id", value_hint = ValueHint::Other)]
    pub(crate) order_id: String,
}

/// `zzu ecard order open` 入参。
#[derive(Debug, Clone, Args)]
pub(crate) struct EcardOrderOpenArgs {
    /// 已创建的学校收银台订单流水号。
    #[arg(long = "order-id", value_hint = ValueHint::Other)]
    pub(crate) order_id: String,

    /// 可选预选支付渠道编码（由 `zzu ecard order channels` 获取）。
    #[arg(long = "channel-id", value_hint = ValueHint::Other)]
    pub(crate) channel_id: Option<String>,
}

// ---------------------------------------------------------------------------
// 校园邮箱域命令树（zzu mail）
// ---------------------------------------------------------------------------

/// `zzu mail` 顶层命令包装。
#[derive(Debug, Clone, Args)]
#[command(
    after_help = help_hint!("mail"),
    after_long_help = examples!("mail unread\n  zzu mail list")
)]
pub(crate) struct MailCommand {
    /// 邮箱域具体子命令。
    #[command(subcommand)]
    pub(crate) subcommand: MailSubcommand,
}

/// 校园邮箱子命令集合。
#[derive(Debug, Clone, Subcommand)]
pub(crate) enum MailSubcommand {
    /// 查询收件箱未读邮件总数。
    Unread,
    /// 分页查询收件箱邮件摘要列表。
    #[command(visible_alias = "messages")]
    List(PaginationArgs),
    /// 获取网页版校园邮箱的完整跳转 URL。
    Open,
}

// ---------------------------------------------------------------------------
// 校园网域命令树（zzu net）
// ---------------------------------------------------------------------------

/// `zzu net` 顶层命令包装。
#[derive(Debug, Clone, Args)]
#[command(
    after_help = help_hint!("net"),
    after_long_help = examples!("net devices\n  zzu net kick --session-id <ID> --dry-run")
)]
pub(crate) struct NetCommand {
    /// 校园网域具体子命令。
    #[command(subcommand)]
    pub(crate) subcommand: NetSubcommand,
}

/// 校园网子命令集合。
#[derive(Debug, Clone, Subcommand)]
pub(crate) enum NetSubcommand {
    /// 登录校园网自助服务并查询当前账号的全部在线终端。
    Devices(NetSelfServiceArgs),
    /// 登录校园网自助服务并强制踢下指定在线终端。
    Kick(NetKickArgs),
}

/// `zzu net devices` 入参。
///
/// 密码通过标准输入、密码文件、本地凭据库或交互掩码读取，避免命令行参数泄露。
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct NetSelfServiceArgs {
    /// 手动指定自助服务根地址（默认 `http://10.2.7.16:8080/Self`）。
    #[arg(
        long = "self-service-url",
        env = "ZZU_SELF_SERVICE_URL",
        value_hint = ValueHint::Url,
        add = ArgValueCandidates::new(crate::completions::self_service_url_candidates)
    )]
    pub(crate) self_service_url: Option<String>,

    /// 指定校园网自助服务登录账号。未显式传入 -a 时，仅使用该账号的记录读写校园网凭据。
    #[arg(long = "net-account", value_hint = ValueHint::Other)]
    pub(crate) net_account: Option<String>,

    /// 从标准输入读取校园网密码。
    #[arg(long = "password-stdin")]
    pub(crate) is_password_stdin: bool,

    /// 登录成功后将校园网账号与密码保存至保险库。
    #[arg(long = "save-credentials")]
    pub(crate) is_save_credentials: bool,
}

/// `zzu net kick` 入参。
#[derive(Debug, Clone, Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct NetKickArgs {
    /// 待踢下线的在线终端会话 ID（由 `zzu net devices` 获取）。
    #[arg(long = "session-id", value_hint = ValueHint::Other)]
    pub(crate) session_id: String,

    /// 手动指定自助服务根地址。
    #[arg(
        long = "self-service-url",
        env = "ZZU_SELF_SERVICE_URL",
        value_hint = ValueHint::Url,
        add = ArgValueCandidates::new(crate::completions::self_service_url_candidates)
    )]
    pub(crate) self_service_url: Option<String>,

    /// 指定校园网自助服务登录账号。未显式传入 -a 时，仅使用该账号的记录读写校园网凭据。
    #[arg(long = "net-account", value_hint = ValueHint::Other)]
    pub(crate) net_account: Option<String>,

    /// 从标准输入读取校园网密码。
    #[arg(long = "password-stdin")]
    pub(crate) is_password_stdin: bool,

    /// 登录成功后将校园网账号与密码保存至保险库。
    #[arg(long = "save-credentials")]
    pub(crate) is_save_credentials: bool,

    /// 仅预演目标设备信息与本机冲突告警，不执行踢下线。
    #[arg(long = "dry-run")]
    pub(crate) is_dry_run: bool,

    /// 跳过踢下线前的交互确认提示。
    #[arg(long = "yes", short = 'y')]
    pub(crate) is_confirmed: bool,
}

// ---------------------------------------------------------------------------
// Schema 自省命令树（zzu schema）
// ---------------------------------------------------------------------------

/// `zzu schema [command_path...]` 入参。
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct SchemaArgs {
    /// 目标子命令路径（为空时输出全命令目录，如 `eas timetable` 或 `"eas timetable"`）。
    #[arg(
        value_hint = ValueHint::Other,
        add = ArgValueCandidates::new(crate::completions::schema_command_candidates)
    )]
    pub(crate) command: Vec<String>,
}

// ---------------------------------------------------------------------------
// 冻结跨模块 CLI 输出契约 DTO
// ---------------------------------------------------------------------------

/// `zzu auth login` 与 `zzu auth relogin` 的登录结果摘要。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AuthLoginOutput {
    /// 本地是否已保存 CAS 密码。
    pub(crate) has_cas_password: bool,
    /// 登录账号（学号或工号）。
    pub(crate) account: String,
    /// 本机使用的设备标识。
    pub(crate) device_id: String,
    /// `userToken` 过期时间（`Asia/Shanghai` 时区）。
    #[schemars(with = "time_schema::ZonedDateTime")]
    pub(crate) expires_at: ZonedDateTime,
    /// `refreshToken` 过期时间（`Asia/Shanghai` 时区）。
    #[schemars(with = "time_schema::ZonedDateTime")]
    pub(crate) refresh_expires_at: ZonedDateTime,
    /// 是否启用了令牌过期自动密码重登。
    #[serde(rename = "autoRelogin")]
    pub(crate) is_auto_relogin: bool,
    /// 本次登录是否成功设置了设备信任。
    #[serde(rename = "deviceTrusted")]
    pub(crate) is_device_trusted: bool,
}

/// `zzu auth status` 的本地登录态与保险库摘要输出。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct AuthStatusOutput {
    /// 当前是否存在已登录且可用的本地会话。
    #[serde(rename = "loggedIn")]
    pub(crate) is_logged_in: bool,
    /// 当前账号的学号或工号（如 `"202400000001"`）。
    pub(crate) account: Option<String>,
    /// 本地令牌寿命状态。
    pub(crate) token_state: TokenState,
    /// `userToken` 过期时间。
    #[schemars(with = "Option<time_schema::ZonedDateTime>")]
    pub(crate) expires_at: Option<ZonedDateTime>,
    /// `refreshToken` 过期时间。
    #[schemars(with = "Option<time_schema::ZonedDateTime>")]
    pub(crate) refresh_expires_at: Option<ZonedDateTime>,
    /// 是否开启了自动重登。
    #[serde(rename = "autoRelogin")]
    pub(crate) is_auto_relogin: bool,
    /// 是否在保险库中保存了 CAS 密码。
    pub(crate) has_cas_password: bool,
    /// 是否在保险库中保存了校园网凭据。
    pub(crate) has_net_credentials: bool,
    /// 是否在保险库中保存了一卡通支付密码。
    pub(crate) has_payment_password: bool,
    /// 当前账号保存的本地默认宿舍房间号。
    pub(crate) default_room: Option<String>,
}

/// `zzu auth trust` 的设备信任更新输出。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DeviceTrustOutput {
    /// 是否为 `--dry-run` 预演模式。
    #[serde(rename = "dryRun")]
    pub(crate) is_dry_run: bool,
    /// 目标设备标识。
    pub(crate) device_id: String,
    /// 更新后（或拟更新为）的设备信任状态。
    pub(crate) is_trusted: bool,
}

/// `zzu auth logout` 的登出回执输出。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AuthLogoutOutput {
    /// 是否为 `--dry-run` 预演模式。
    #[serde(rename = "dryRun")]
    pub(crate) is_dry_run: bool,
    /// 登出的目标账号。
    pub(crate) account: String,
    /// 是否同时清除了已保存密码等凭据。
    #[serde(rename = "purgedCredentials")]
    pub(crate) has_purged_credentials: bool,
}

/// 单点登录或网页版校园邮箱的跳转地址。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WebUrlOutput {
    /// 目标服务标识，如 `library`、`eas:timetable` 或 `webmail`。
    pub(crate) target: String,
    /// 完整跳转 URL，可能含短期登录票据。
    pub(crate) url: String,
}

/// `zzu eas current-semester` 的当前学期与今日教学周组合输出。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CurrentSemesterOutput {
    /// 教务系统当前学期元数据。
    pub(crate) semester: zzu::eas::Semester,
    /// 上海时区下的今日公历日期。
    #[schemars(with = "time_schema::Date")]
    pub(crate) today: Date,
    /// 按当前学期校历换算出的今日教学周序号；不在学期范围内时为 `null`。
    pub(crate) current_week: Option<u32>,
}

/// `zzu ecard balance` 的校园卡余额输出。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct EcardBalanceOutput {
    /// 精确十进制校园卡余额。
    pub(crate) balance: Decimal,
    /// 货币单位代码（固定为 `"CNY"`）。
    pub(crate) currency: String,
}

/// `zzu ecard rooms` 的电控位置目录条目。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct LocationItem {
    /// 位置编码或完整房间号。
    pub(crate) id: String,
    /// 位置中文显示名称。
    pub(crate) name: String,
}

/// `zzu ecard set-room` 的默认宿舍房间设置回执。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DefaultRoomOutput {
    /// 关联的校园账号。
    pub(crate) account: String,
    /// 保存后的四段默认宿舍房间号。
    pub(crate) room: String,
}

/// `zzu ecard recharge-energy` 的宿舍电费充值（含预演）输出。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct EnergyRechargeOutput {
    /// 是否为 `--dry-run` 预演模式。
    #[serde(rename = "dryRun")]
    pub(crate) is_dry_run: bool,
    /// 是否已完成实际扣款充值。
    #[serde(rename = "recharged")]
    pub(crate) is_recharged: bool,
    /// 充值目标房间号。
    pub(crate) room: String,
    /// 反查得到的完整中文宿舍房间名称。
    pub(crate) room_name: Option<String>,
    /// 充值金额（单位：元）。
    pub(crate) amount: Decimal,
    /// 充值前的房间剩余电量（单位：度）。
    pub(crate) remaining_energy_before: f64,
    /// 充值前的校园卡余额（单位：元）。
    pub(crate) card_balance_before: Decimal,
    /// 预估充值后的校园卡余额（单位：元）。
    pub(crate) estimated_balance_after: Decimal,
    /// 当前校园卡余额是否足以支付本次充值金额。
    #[serde(rename = "balanceSufficient")]
    pub(crate) is_balance_sufficient: bool,
}

/// `zzu ecard order config` 的充值面额与网页收银台开关输出。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RechargeConfigOutput {
    /// 服务端预设的可选充值面额（单位：元）。
    pub(crate) amounts: Vec<Decimal>,
    /// 服务端是否开放网页收银台充值。
    pub(crate) is_browser_payment_enabled: bool,
}

/// `zzu ecard order create` 的脱敏订单摘要输出（不含支付凭据与完整跳转地址）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct OrderSummaryOutput {
    /// 是否为 `--dry-run` 预演模式。
    #[serde(rename = "dryRun")]
    pub(crate) is_dry_run: bool,
    /// 是否已实际创建订单。
    #[serde(rename = "created")]
    pub(crate) is_created: bool,
    /// 学校收银台订单流水号；预演模式下为 `null`。
    pub(crate) order_id: Option<String>,
    /// 充值金额（单位：元）。
    pub(crate) amount: Decimal,
    /// 货币单位代码（固定为 `"CNY"`）。
    pub(crate) currency: String,
}

/// `zzu ecard order channels` 的单条支付渠道输出。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PaymentChannelItem {
    /// 支付渠道编码。
    pub(crate) id: String,
    /// 支付渠道显示名称。
    pub(crate) name: String,
    /// 渠道关联的收款账户标识。
    pub(crate) account_id: Option<String>,
}

/// `zzu ecard order open` 返回的订单信息与收银台地址。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct OrderCheckoutOutput {
    /// 订单流水号。
    pub(crate) order_id: String,
    /// 充值金额（单位：元）。
    pub(crate) amount: Decimal,
    /// 预选支付渠道编码；未指定时为 `null`。
    pub(crate) channel_id: Option<String>,
    /// 学校收银台的完整跳转 URL，可能含支付凭据。
    pub(crate) url: String,
}

/// `zzu mail unread` 的收件箱未读邮件计数输出。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct MailUnreadOutput {
    /// 收件箱当前未读邮件数。
    pub(crate) unread_count: u32,
}

/// `zzu net kick` 的强制下线回执输出。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct NetKickOutput {
    /// 是否为 `--dry-run` 预演模式。
    #[serde(rename = "dryRun")]
    pub(crate) is_dry_run: bool,
    /// 是否已执行强制下线。
    #[serde(rename = "kicked")]
    pub(crate) is_kicked: bool,
    /// 被踢终端会话 ID。
    pub(crate) session_id: String,
    /// 目标终端 IP 地址。
    pub(crate) ip: Option<String>,
    /// 目标终端 MAC 地址。
    pub(crate) mac: Option<String>,
    /// 目标终端设备类型。
    pub(crate) terminal_type: Option<String>,
    /// 目标终端是否命中本机当前出口 IP。
    pub(crate) is_current_machine: bool,
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn cli_parsers_validate_week_unit_and_time_ranges() {
        assert_eq!(
            " Current ".parse::<WeekSelector>().expect("current week"),
            WeekSelector::Current
        );
        assert_eq!(
            "5".parse::<WeekSelector>().expect("week 5"),
            WeekSelector::Number(NonZeroU32::new(5).expect("non-zero"))
        );
        for bad_week in ["", "0", "-1", "week1"] {
            assert!(bad_week.parse::<WeekSelector>().is_err(), "{bad_week}");
        }

        assert_eq!(
            " 1 - 2 ".parse::<UnitRangeSpec>().expect("unit range"),
            UnitRangeSpec { start: 1, end: 2 }
        );
        assert_eq!(
            "3".parse::<UnitRangeSpec>().expect("single unit"),
            UnitRangeSpec { start: 3, end: 3 }
        );
        for bad_unit in ["", "0", "0-2", "3-1", "1-2-3", "a-b"] {
            assert!(bad_unit.parse::<UnitRangeSpec>().is_err(), "{bad_unit}");
        }

        let range = " 08:00 - 09:40 "
            .parse::<TimeRangeSpec>()
            .expect("time range");
        assert_eq!(range.start, Time::constant(8, 0, 0, 0));
        assert_eq!(range.end, Time::constant(9, 40, 0, 0));
        for bad_time in ["", "08:00", "08:00-08:00", "10:00-09:00", "25:00-26:00"] {
            assert!(bad_time.parse::<TimeRangeSpec>().is_err(), "{bad_time}");
        }
    }

    #[test]
    fn command_tree_passes_clap_invariants_forbids_plaintext_secret_flags_and_enforces_conflicts() {
        fn assert_no_value_secret_flags(cmd: &clap::Command, path: &str) {
            for arg in cmd.get_arguments() {
                if arg.get_action().takes_values()
                    && let Some(long) = arg.get_long()
                {
                    assert!(
                        !long.contains("password") && !long.contains("secret"),
                        "{path} 暴露了带值敏感参数 --{long}，存在进程表与历史泄露风险"
                    );
                }
            }
            for sub in cmd.get_subcommands() {
                let child_path = format!("{path} {}", sub.get_name());
                assert_no_value_secret_flags(sub, &child_path);
            }
        }

        let root = Cli::command();
        root.clone().debug_assert();
        assert_no_value_secret_flags(&root, "zzu");

        for conflicting in [
            &[
                "zzu",
                "auth",
                "login",
                "--no-save-password",
                "--auto-relogin",
            ][..],
            &[
                "zzu",
                "auth",
                "login",
                "--auto-relogin",
                "--no-auto-relogin",
            ],
            &[
                "zzu",
                "auth",
                "login",
                "--trust-device",
                "--no-trust-device",
            ],
            &[
                "zzu",
                "auth",
                "relogin",
                "--auto-relogin",
                "--no-auto-relogin",
            ],
        ] {
            let err = Cli::try_parse_from(conflicting).expect_err("互斥标志必须被拒绝");
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{conflicting:?}"
            );
        }
    }

    #[test]
    fn env_flag_parser_accepts_numeric_and_textual_booleans_while_keeping_set_true() {
        assert!(parse_env_flag("1"));
        assert!(parse_env_flag("true"));
        assert!(parse_env_flag("yes"));
        assert!(!parse_env_flag("0"));
        assert!(!parse_env_flag("false"));
        assert!(!parse_env_flag("FALSE"));
        assert!(!parse_env_flag(""));
        assert!(!parse_env_flag("   "));

        let cmd = Cli::command();
        for long_name in ["no-input", "no-color"] {
            let arg = cmd
                .get_arguments()
                .find(|arg| arg.get_long() == Some(long_name))
                .expect("global boolean flag must exist");
            assert!(
                !arg.get_action().takes_values(),
                "--{long_name} must keep SetTrue (takesValue = false)"
            );
        }

        let parsed = Cli::try_parse_from(["zzu", "--no-input", "--no-color", "auth", "status"])
            .expect("cli boolean flags parse");
        assert!(parsed.global.is_no_input);
        assert!(parsed.global.is_no_color);
    }
}
