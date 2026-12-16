//! 命令自省与 JSON Schema 导出子命令（`zzu schema`）。
//! 从 clap 命令树读取参数，使用 CLI 与 zzu 的实际输出类型生成序列化契约。

use clap::{Arg, ArgAction, Command, CommandFactory};
use schemars::{
    JsonSchema, Schema,
    generate::SchemaSettings,
    transform::{Transform, transform_subschemas},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    cli::{
        AuthLoginOutput, AuthLogoutOutput, AuthStatusOutput, ClassroomsQueryInput, Cli,
        CurrentSemesterOutput, DefaultRoomOutput, DeviceTrustOutput, EcardBalanceOutput,
        EnergyRechargeOutput, LocationItem, MailUnreadOutput, NetKickOutput, OrderCheckoutOutput,
        OrderSummaryOutput, PaymentChannelItem, RechargeConfigOutput, SchemaArgs, WebUrlOutput,
    },
    error::{CliError, CliErrorEnvelope, CliResult, ErrorCode},
    output::HumanView,
    session::AppContext,
};

/// 执行 `zzu schema` 领域子命令。
///
/// 无参数时导出全部叶子子命令的结构化目录；传入目标命令路径时，导出该命令的入参反射、
/// 出参 JSON Schema 与 `stderr` 错误信封 Schema。
///
/// # Errors
///
/// - 指定的命令路径不存在，或仅指向无直接动作的命令分组时，返回退出码 `7`（`not_found`）。
/// - JSON Schema 序列化或输出渲染失败时，返回对应 [`CliError`]。
pub(crate) fn run(args: &SchemaArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    let mut root = Cli::command();
    root.build();

    if args.command.is_empty() {
        let output = SchemaCommandOutput::Catalog(build_command_catalog(&root)?);
        return ctx.output.render(&output, build_schema_output_table);
    }

    let tokens = parse_command_tokens(&args.command);
    if tokens.is_empty() {
        return Err(command_not_found_error("", &root));
    }

    let resolved = resolve_leaf_command(&root, &tokens)?;
    let output = SchemaCommandOutput::Detail(Box::new(build_command_schema_document(&resolved)?));
    ctx.output.render(&output, build_schema_output_table)
}

// ---------------------------------------------------------------------------
// `zzu schema` 自身输出契约 DTO
// ---------------------------------------------------------------------------

/// 子命令的读写操作分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum CommandAccess {
    /// 只读查询，不修改账户、保险库、网络会话或资金状态。
    ReadOnly,
    /// 写操作，会变更本地凭据、远端会话、订单或资金余额。
    Write,
}

impl CommandAccess {
    const fn label_zh(self) -> &'static str {
        match self {
            Self::ReadOnly => "只读",
            Self::Write => "写入",
        }
    }
}

/// 全命令目录中的单条叶子命令摘要。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CommandCatalogItem {
    /// 规范化子命令路径（如 `"eas timetable"`、`"ecard order create"`）。
    command: String,
    /// 支持的可见命令别名列表（如 `["eas transcript"]`）。
    aliases: Vec<String>,
    /// 简洁中文功能说明。
    summary: String,
    /// 操作读写属性。
    access: CommandAccess,
    /// 是否提供 `--dry-run` 预演与 `--yes` 确认选项。
    has_write_guard: bool,
    /// 成功输出格式与载荷类型概述。
    output_summary: String,
}

/// 单个命令行位置参数或选项的结构化描述。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)]
struct CommandArgSchema {
    /// `clap` 参数内部标识。
    id: String,
    /// 长选项名称（含 `--` 前缀，如 `"--semester-id"`）。
    long: Option<String>,
    /// 短选项名称（含 `-` 前缀，如 `"-a"`）。
    short: Option<String>,
    /// 绑定的环境变量名（如 `"ZZU_ACCOUNT"`）。
    env: Option<String>,
    /// 是否接受参数取值（`false` 表示布尔开关或计数类无值标志）。
    pub(crate) takes_value: bool,
    /// 是否为必填参数。
    #[serde(rename = "required")]
    is_required: bool,
    /// 是否为继承自顶层的全局参数。
    is_global: bool,
    /// 是否接受多个取值。
    #[serde(rename = "multiple")]
    is_multiple: bool,
    /// 参数默认值列表。
    default_values: Vec<String>,
    /// 枚举参数的可选取值列表。
    possible_values: Vec<String>,
    /// 参数中文说明文本。
    description: Option<String>,
}

/// 叶子子命令的完整入参契约。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CommandInputSchema {
    /// 位置参数列表。
    positionals: Vec<CommandArgSchema>,
    /// 选项与标志列表（含全局标志）。
    options: Vec<CommandArgSchema>,
    /// 当命令支持 `--input-json` 时附带的标准反序列化 JSON Schema。
    input_json_schema: Option<Value>,
}

/// 叶子子命令的标准输出契约。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CommandOutputSchema {
    /// 输出载荷的媒体类型。
    media_type: String,
    /// 支持的输出模式标识列表。
    supported_formats: Vec<String>,
    /// 输出模式与格式约束说明。
    description: String,
    /// 结构化输出的 JSON Schema。
    schema: Value,
}

/// 指定叶子子命令的完整自省文档。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CommandSchemaDocument {
    /// 规范化子命令路径（如 `"eas timetable"`）。
    command: String,
    /// 含二进制名的完整调用前缀（如 `"zzu eas timetable"`）。
    full_command: String,
    /// 支持的可见别名路径列表。
    aliases: Vec<String>,
    /// 子命令中文功能摘要。
    summary: String,
    /// 操作读写属性。
    access: CommandAccess,
    /// 是否提供 `--dry-run` 预演与 `--yes` 确认选项。
    has_write_guard: bool,
    /// 入参反射契约。
    input: CommandInputSchema,
    /// 出参契约与 JSON Schema。
    output: CommandOutputSchema,
    /// 非零退出码时写入 `stderr` 的错误信封 JSON Schema。
    error_schema: Value,
}

/// `zzu schema` 命令本身的联合输出结构（无参目录或单命令文档）。
#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(untagged)]
enum SchemaCommandOutput {
    /// 无参调用时的全命令目录数组。
    Catalog(Vec<CommandCatalogItem>),
    /// 指定子命令时的完整自省文档。
    Detail(Box<CommandSchemaDocument>),
}

// ---------------------------------------------------------------------------
// Clap 命令树反射与路径解析
// ---------------------------------------------------------------------------

struct ResolvedLeaf<'a> {
    path: String,
    aliases: Vec<String>,
    command: &'a Command,
}

fn parse_command_tokens(raw_args: &[String]) -> Vec<String> {
    let mut tokens: Vec<String> = raw_args
        .iter()
        .flat_map(|segment| segment.split_whitespace())
        .map(ToOwned::to_owned)
        .collect();
    // 兼容调用方直接传入带二进制名前缀的 `fullCommand`（如 `"zzu eas timetable"`）。
    if tokens.len() > 1 && tokens[0] == "zzu" {
        tokens.remove(0);
    }
    tokens
}

struct LeafCollector<'a> {
    prefix: Vec<String>,
    leaves: Vec<ResolvedLeaf<'a>>,
}

impl<'a> LeafCollector<'a> {
    fn new() -> Self {
        Self {
            prefix: Vec::new(),
            leaves: Vec::new(),
        }
    }

    fn collect(&mut self, node: &'a Command, alias_prefixes: &[Vec<String>]) {
        let children: Vec<&Command> = node
            .get_subcommands()
            .filter(|sub| sub.get_name() != "help")
            .collect();

        if children.is_empty() {
            if self.prefix.is_empty() {
                return;
            }
            let path = self.prefix.join(" ");
            let aliases: Vec<String> = alias_prefixes
                .iter()
                .map(|parts| parts.join(" "))
                .filter(|candidate| candidate != &path)
                .collect();
            self.leaves.push(ResolvedLeaf {
                path,
                aliases,
                command: node,
            });
            return;
        }

        for child in children {
            self.prefix.push(child.get_name().to_owned());
            let mut next_alias_prefixes = Vec::new();
            for base in alias_prefixes {
                let mut canonical = base.clone();
                canonical.push(child.get_name().to_owned());
                next_alias_prefixes.push(canonical);

                for alias in child.get_visible_aliases() {
                    let mut aliased = base.clone();
                    aliased.push(alias.to_owned());
                    next_alias_prefixes.push(aliased);
                }
            }
            self.collect(child, &next_alias_prefixes);
            self.prefix.pop();
        }
    }
}

fn collect_leaf_commands(root: &Command) -> Vec<ResolvedLeaf<'_>> {
    let mut collector = LeafCollector::new();
    let alias_prefixes = [Vec::new()];
    collector.collect(root, &alias_prefixes);
    collector.leaves
}

fn resolve_leaf_command<'a>(root: &'a Command, tokens: &[String]) -> CliResult<ResolvedLeaf<'a>> {
    let mut current = root;
    let mut canonical_path = Vec::with_capacity(tokens.len());

    for token in tokens {
        let Some(next) = find_child_command(current, token) else {
            return Err(command_not_found_error(&tokens.join(" "), root));
        };
        canonical_path.push(next.get_name().to_owned());
        current = next;
    }

    let has_user_subcommands = current
        .get_subcommands()
        .any(|sub| sub.get_name() != "help");
    if has_user_subcommands {
        let group_path = canonical_path.join(" ");
        let group_prefix = format!("{group_path} ");
        let children: Vec<String> = collect_leaf_commands(root)
            .into_iter()
            .filter(|leaf| leaf.path.starts_with(&group_prefix))
            .map(|leaf| format!("zzu schema {}", leaf.path))
            .collect();
        return Err(CliError::not_found(
            format!("命令路径 \"{group_path}\" 是命令分组而非叶子命令"),
            "请指定该分组下的具体叶子子命令，或执行 zzu schema 查看完整命令目录。",
        )
        .with_next_commands(children));
    }

    let canonical = canonical_path.join(" ");
    let aliases = collect_leaf_commands(root)
        .into_iter()
        .find(|leaf| leaf.path == canonical)
        .map_or_else(Vec::new, |leaf| leaf.aliases);

    Ok(ResolvedLeaf {
        path: canonical,
        aliases,
        command: current,
    })
}

fn find_child_command<'a>(parent: &'a Command, token: &str) -> Option<&'a Command> {
    parent.get_subcommands().find(|sub| {
        sub.get_name() != "help"
            && (sub.get_name() == token || sub.get_all_aliases().any(|alias| alias == token))
    })
}

fn command_not_found_error(query: &str, root: &Command) -> CliError {
    let suggestions = suggest_candidate_commands(query, root);
    let message = if query.is_empty() {
        "未指定有效的子命令路径".to_owned()
    } else {
        format!("未找到子命令路径 \"{query}\"")
    };
    CliError::not_found(
        message,
        "请核对子命令拼写，或执行 zzu schema 查看全部可用子命令。",
    )
    .with_next_commands(suggestions)
}

fn suggest_candidate_commands(query: &str, root: &Command) -> Vec<String> {
    let normalized = query.trim().to_ascii_lowercase();
    let query_words: Vec<&str> = normalized.split_whitespace().collect();
    if query_words.is_empty() {
        return vec!["zzu schema".to_owned()];
    }

    let mut scored: Vec<(usize, String)> = collect_leaf_commands(root)
        .into_iter()
        .filter_map(|leaf| {
            let path_lower = leaf.path.to_ascii_lowercase();
            let mut score = 0_usize;
            if path_lower.contains(&normalized)
                || leaf
                    .aliases
                    .iter()
                    .any(|alias| alias.to_ascii_lowercase().contains(&normalized))
            {
                score += 10;
            }
            for word in &query_words {
                if path_lower.contains(word) {
                    score += 1;
                }
            }
            (score > 0).then(|| (score, format!("zzu schema {}", leaf.path)))
        })
        .collect();

    scored.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    let mut matched: Vec<String> = scored.into_iter().take(5).map(|(_, cmd)| cmd).collect();
    if matched.is_empty() {
        matched.push("zzu schema".to_owned());
    }
    matched
}

fn extract_input_schema(command: &Command, meta: &CommandMeta) -> CliResult<CommandInputSchema> {
    let positionals = command
        .get_positionals()
        .filter(|arg| !is_builtin_help_or_version(arg))
        .map(extract_arg_schema)
        .collect();

    let options = command
        .get_arguments()
        .filter(|arg| !arg.is_positional() && !is_builtin_help_or_version(arg))
        .map(extract_arg_schema)
        .collect();

    let input_json_schema = match meta.input_json_schema {
        Some(builder) => Some(builder()?),
        None => None,
    };

    Ok(CommandInputSchema {
        positionals,
        options,
        input_json_schema,
    })
}

fn is_builtin_help_or_version(arg: &Arg) -> bool {
    let id = arg.get_id().as_str();
    id == "help" || id == "version"
}

fn extract_arg_schema(arg: &Arg) -> CommandArgSchema {
    let is_multiple = matches!(arg.get_action(), ArgAction::Append | ArgAction::Count)
        || arg
            .get_num_args()
            .is_some_and(|range| range.takes_values() && range.max_values() > 1);

    let default_values = if arg.is_hide_default_value_set() {
        Vec::new()
    } else {
        arg.get_default_values()
            .iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect()
    };

    let possible_values = if arg.is_hide_possible_values_set() {
        Vec::new()
    } else {
        arg.get_possible_values()
            .into_iter()
            .filter(|value| !value.is_hide_set())
            .map(|value| value.get_name().to_owned())
            .collect()
    };

    CommandArgSchema {
        id: arg.get_id().as_str().to_owned(),
        long: arg.get_long().map(|name| format!("--{name}")),
        short: arg.get_short().map(|ch| format!("-{ch}")),
        env: arg
            .get_env()
            .map(|value| value.to_string_lossy().into_owned())
            .or_else(|| (arg.get_long() == Some("format")).then(|| "ZZU_FORMAT".to_owned())),
        takes_value: arg.get_action().takes_values(),
        is_required: arg.is_required_set(),
        is_global: arg.is_global_set(),
        is_multiple,
        default_values,
        possible_values,
        description: arg.get_help().map(ToString::to_string),
    }
}

fn has_confirmation_flag(command: &Command) -> bool {
    command
        .get_arguments()
        .any(|arg| arg.get_long() == Some("yes"))
}

fn build_command_catalog(root: &Command) -> CliResult<Vec<CommandCatalogItem>> {
    let mut items = Vec::new();
    for leaf in collect_leaf_commands(root) {
        let meta = lookup_command_meta(&leaf.path)?;
        let summary = leaf
            .command
            .get_about()
            .map_or_else(|| meta.output_summary.to_owned(), ToString::to_string);
        items.push(CommandCatalogItem {
            command: leaf.path,
            aliases: leaf.aliases,
            summary,
            access: meta.access,
            has_write_guard: has_confirmation_flag(leaf.command),
            output_summary: meta.output_summary.to_owned(),
        });
    }
    Ok(items)
}

fn build_command_schema_document(leaf: &ResolvedLeaf<'_>) -> CliResult<CommandSchemaDocument> {
    let meta = lookup_command_meta(&leaf.path)?;
    let summary = leaf
        .command
        .get_about()
        .map_or_else(|| meta.output_summary.to_owned(), ToString::to_string);
    let input = extract_input_schema(leaf.command, &meta)?;
    let has_write_guard = has_confirmation_flag(leaf.command);
    let output = build_output_schema(&meta, has_write_guard)?;
    let error_schema = serialize_schema::<CliErrorEnvelope>()?;

    Ok(CommandSchemaDocument {
        full_command: format!("zzu {}", leaf.path),
        command: leaf.path.clone(),
        aliases: leaf.aliases.clone(),
        summary,
        access: meta.access,
        has_write_guard,
        input,
        output,
        error_schema,
    })
}

fn build_output_schema(
    meta: &CommandMeta,
    has_write_guard: bool,
) -> CliResult<CommandOutputSchema> {
    Ok(CommandOutputSchema {
        media_type: meta.media_type.to_owned(),
        supported_formats: meta
            .supported_formats
            .iter()
            .map(|format| (*format).to_owned())
            .collect(),
        description: if has_write_guard {
            "支持 --dry-run 预演与 --yes 非交互确认；非 TTY 默认输出紧凑 JSON。"
        } else {
            meta.output_description
        }
        .to_owned(),
        schema: (meta.output_schema)()?,
    })
}

fn build_schema_output_table(output: &SchemaCommandOutput) -> HumanView {
    match output {
        SchemaCommandOutput::Catalog(items) => build_catalog_table(items),
        SchemaCommandOutput::Detail(doc) => build_detail_table(doc),
    }
}

fn build_catalog_table(items: &[CommandCatalogItem]) -> HumanView {
    let mut table = HumanView::new(["命令", "属性", "说明"]).with_preferred_columns([0, 1]);
    for item in items {
        let access_label = if item.command == "auth logout" {
            "仅 --purge 需确认".to_owned()
        } else if item.has_write_guard {
            "需确认".to_owned()
        } else {
            item.access.label_zh().to_owned()
        };
        table.push_row([
            item.command.as_str(),
            access_label.as_str(),
            item.summary.as_str(),
        ]);
    }
    table.with_empty_message("未发现任何可用子命令")
}

fn build_detail_table(doc: &CommandSchemaDocument) -> HumanView {
    let mut table = HumanView::detail();
    table.push_row(["命令", doc.full_command.as_str()]);
    if !doc.aliases.is_empty() {
        table.push_row(["别名", &doc.aliases.join(", ")]);
    }
    table.push_row(["说明", doc.summary.as_str()]);
    let access_text = if doc.has_write_guard {
        format!(
            "{}（支持 --dry-run 预演与 --yes 确认）",
            doc.access.label_zh()
        )
    } else {
        doc.access.label_zh().to_owned()
    };
    table.push_row(["属性", access_text.as_str()]);
    table.push_row(["输出类型", doc.output.media_type.as_str()]);
    table.push_row(["支持格式", &doc.output.supported_formats.join(", ")]);
    table.push_row(["输出约束", doc.output.description.as_str()]);
    let local_options = doc
        .input
        .options
        .iter()
        .filter(|opt| !opt.is_global)
        .filter_map(|opt| opt.long.as_deref().or(opt.short.as_deref()))
        .collect::<Vec<_>>();
    let positionals = doc
        .input
        .positionals
        .iter()
        .map(|arg| arg.id.as_str())
        .collect::<Vec<_>>();
    if !positionals.is_empty() {
        table.push_row(["位置参数", &positionals.join(", ")]);
    }
    if !local_options.is_empty() {
        table.push_row(["专属选项", &local_options.join(", ")]);
    }
    if doc.input.input_json_schema.is_some() {
        table.push_row(["JSON 入参", "支持 --input-json（已附带严格 Schema）"]);
    }
    table.push_row(["提示", "使用 --json 查看完整机器可读 JSON Schema。"]);
    table
}

// ---------------------------------------------------------------------------
// 叶子命令输出契约注册表与 Schema 生成器
// ---------------------------------------------------------------------------

type SchemaBuilder = fn() -> CliResult<Value>;

const STANDARD_JSON_FORMATS: &[&str] = &["table", "plain", "json", "ndjson", "md"];
const TIMETABLE_FORMATS: &[&str] = &["table", "plain", "json", "ndjson", "md", "ics"];

struct CommandMeta {
    access: CommandAccess,
    output_summary: &'static str,
    media_type: &'static str,
    supported_formats: &'static [&'static str],
    output_description: &'static str,
    output_schema: SchemaBuilder,
    input_json_schema: Option<SchemaBuilder>,
}

impl CommandMeta {
    const fn json_read(output_summary: &'static str, output_schema: SchemaBuilder) -> Self {
        Self {
            access: CommandAccess::ReadOnly,
            output_summary,
            media_type: "application/json",
            supported_formats: STANDARD_JSON_FORMATS,
            output_description: "支持 table、plain、json、ndjson 与 md 输出；非终端环境默认输出紧凑 JSON。",
            output_schema,
            input_json_schema: None,
        }
    }

    const fn json_write(output_summary: &'static str, output_schema: SchemaBuilder) -> Self {
        Self {
            access: CommandAccess::Write,
            ..Self::json_read(output_summary, output_schema)
        }
    }
}

#[derive(Clone)]
struct CloseOutputObjects;

impl Transform for CloseOutputObjects {
    fn transform(&mut self, schema: &mut Schema) {
        if let Some(object) = schema.as_object_mut()
            && object.contains_key("properties")
            && !object.contains_key("additionalProperties")
            && !object.contains_key("patternProperties")
        {
            object.insert("additionalProperties".into(), Value::Bool(false));
        }
        transform_subschemas(self, schema);
    }
}

fn serialize_schema<T: JsonSchema>() -> CliResult<Value> {
    let root_schema = SchemaSettings::default()
        .for_serialize()
        .with_transform(CloseOutputObjects)
        .into_generator()
        .into_root_schema_for::<T>();
    serde_json::to_value(root_schema).map_err(|error| {
        CliError::new(
            ErrorCode::Decode,
            format!("生成序列化 JSON Schema 失败：{error}"),
            "请升级客户端或向维护者反馈该问题。",
        )
    })
}

fn deserialize_schema<T: JsonSchema>() -> CliResult<Value> {
    let root_schema = SchemaSettings::default()
        .into_generator()
        .into_root_schema_for::<T>();
    serde_json::to_value(root_schema).map_err(|error| {
        CliError::new(
            ErrorCode::Decode,
            format!("生成反序列化 JSON Schema 失败：{error}"),
            "请升级客户端或向维护者反馈该问题。",
        )
    })
}

fn lookup_command_meta(path: &str) -> CliResult<CommandMeta> {
    lookup_auth_or_eas_meta(path)
        .or_else(|| lookup_ecard_meta(path))
        .or_else(|| lookup_mail_net_or_meta_cmd(path))
        .ok_or_else(|| {
            CliError::not_found(
                format!("未登记命令 \"{path}\" 的 Schema 元数据"),
                "请执行 zzu schema 查看已登记的全部命令。",
            )
        })
}

fn lookup_auth_or_eas_meta(path: &str) -> Option<CommandMeta> {
    match path {
        "auth login" | "auth relogin" => Some(CommandMeta::json_write(
            "json (AuthLoginOutput)",
            serialize_schema::<AuthLoginOutput>,
        )),
        "auth status" => Some(CommandMeta::json_read(
            "json (AuthStatusOutput)",
            serialize_schema::<AuthStatusOutput>,
        )),
        "auth whoami" => Some(CommandMeta::json_read(
            "json (PersonalInfo)",
            serialize_schema::<zzu::auth::PersonalInfo>,
        )),
        "auth devices" => Some(CommandMeta::json_read(
            "json (DevicePage)",
            serialize_schema::<zzu::auth::DevicePage>,
        )),
        "auth trust" => Some(CommandMeta::json_write(
            "json (DeviceTrustOutput)",
            serialize_schema::<DeviceTrustOutput>,
        )),
        "auth sso" => Some(CommandMeta::json_read(
            "json (WebUrlOutput)",
            serialize_schema::<WebUrlOutput>,
        )),
        "auth logout" => Some(CommandMeta::json_write(
            "json (AuthLogoutOutput)",
            serialize_schema::<AuthLogoutOutput>,
        )),
        "eas current-semester" => Some(CommandMeta::json_read(
            "json (CurrentSemesterOutput)",
            serialize_schema::<CurrentSemesterOutput>,
        )),
        "eas semesters" => Some(CommandMeta::json_read(
            "json (Semester[])",
            serialize_schema::<Vec<zzu::eas::Semester>>,
        )),
        "eas timetable" => Some(CommandMeta {
            access: CommandAccess::ReadOnly,
            output_summary: "json (Timetable) / ics",
            media_type: "application/json",
            supported_formats: TIMETABLE_FORMATS,
            output_description: "支持 table、plain、json、ndjson、md 与 RFC 5545 iCalendar（--format ics）导出。",
            output_schema: serialize_schema::<zzu::eas::Timetable>,
            input_json_schema: None,
        }),
        "eas grades" => Some(CommandMeta::json_read(
            "json (Transcript)",
            serialize_schema::<zzu::eas::Transcript>,
        )),
        "eas exams" => Some(CommandMeta::json_read(
            "json (Exam[])",
            serialize_schema::<Vec<zzu::eas::Exam>>,
        )),
        "eas plan" => Some(CommandMeta::json_read(
            "json (ProgramCompletion[])",
            serialize_schema::<Vec<zzu::eas::ProgramCompletion>>,
        )),
        "eas classroom-catalog" => Some(CommandMeta::json_read(
            "json (ClassroomCatalog)",
            serialize_schema::<zzu::eas::ClassroomCatalog>,
        )),
        "eas classrooms" => Some(CommandMeta {
            access: CommandAccess::ReadOnly,
            output_summary: "json (ClassroomPage)",
            media_type: "application/json",
            supported_formats: STANDARD_JSON_FORMATS,
            output_description: "单页与全量并发模式统一输出 ClassroomPage；支持 --input-json 严格入参。",
            output_schema: serialize_schema::<zzu::eas::ClassroomPage>,
            input_json_schema: Some(deserialize_schema::<ClassroomsQueryInput>),
        }),
        _ => None,
    }
}

fn lookup_ecard_meta(path: &str) -> Option<CommandMeta> {
    match path {
        "ecard balance" => Some(CommandMeta::json_read(
            "json (EcardBalanceOutput)",
            serialize_schema::<EcardBalanceOutput>,
        )),
        "ecard bills" => Some(CommandMeta::json_read(
            "json (Transaction[])",
            serialize_schema::<Vec<zzu::ecard::Transaction>>,
        )),
        "ecard rooms" => Some(CommandMeta::json_read(
            "json (LocationItem[])",
            serialize_schema::<Vec<LocationItem>>,
        )),
        "ecard set-room" => Some(CommandMeta::json_write(
            "json (DefaultRoomOutput)",
            serialize_schema::<DefaultRoomOutput>,
        )),
        "ecard energy" => Some(CommandMeta::json_read(
            "json (EnergyAccount)",
            serialize_schema::<zzu::ecard::EnergyAccount>,
        )),
        "ecard recharge-energy" => Some(CommandMeta::json_write(
            "json (EnergyRechargeOutput)",
            serialize_schema::<EnergyRechargeOutput>,
        )),
        "ecard order config" => Some(CommandMeta::json_read(
            "json (RechargeConfigOutput)",
            serialize_schema::<RechargeConfigOutput>,
        )),
        "ecard order create" => Some(CommandMeta::json_write(
            "json (OrderSummaryOutput)",
            serialize_schema::<OrderSummaryOutput>,
        )),
        "ecard order channels" => Some(CommandMeta::json_read(
            "json (PaymentChannelItem[])",
            serialize_schema::<Vec<PaymentChannelItem>>,
        )),
        "ecard order open" => Some(CommandMeta::json_read(
            "json (OrderCheckoutOutput)",
            serialize_schema::<OrderCheckoutOutput>,
        )),
        _ => None,
    }
}

fn lookup_mail_net_or_meta_cmd(path: &str) -> Option<CommandMeta> {
    match path {
        "mail unread" => Some(CommandMeta::json_read(
            "json (MailUnreadOutput)",
            serialize_schema::<MailUnreadOutput>,
        )),
        "mail list" => Some(CommandMeta::json_read(
            "json (MailMessagePage)",
            serialize_schema::<zzu::mail::MailMessagePage>,
        )),
        "mail open" => Some(CommandMeta::json_read(
            "json (WebUrlOutput)",
            serialize_schema::<WebUrlOutput>,
        )),
        "net devices" => Some(CommandMeta::json_read(
            "json (OnlineDevice[])",
            serialize_schema::<Vec<zzu::network::OnlineDevice>>,
        )),
        "net kick" => Some(CommandMeta::json_write(
            "json (NetKickOutput)",
            serialize_schema::<NetKickOutput>,
        )),
        "schema" => Some(CommandMeta::json_read(
            "json (CommandCatalogItem[] | CommandSchemaDocument)",
            serialize_schema::<SchemaCommandOutput>,
        )),
        _ => None,
    }
}

pub(crate) fn offers_ics(root: &Command, path: &str) -> bool {
    collect_leaf_commands(root).iter().any(|leaf| {
        (path.is_empty()
            || leaf.path == path
            || leaf
                .path
                .strip_prefix(path)
                .is_some_and(|tail| tail.starts_with(' ')))
            && supports_ics(&leaf.path)
    })
}

fn supports_ics(path: &str) -> bool {
    lookup_command_meta(path).is_ok_and(|meta| meta.supported_formats.contains(&"ics"))
}

fn invocation_schema(path: &str, has_target: bool) -> CliResult<Value> {
    match (path, has_target) {
        ("schema", false) => serialize_schema::<Vec<CommandCatalogItem>>(),
        ("schema", true) => serialize_schema::<CommandSchemaDocument>(),
        _ => (lookup_command_meta(path)?.output_schema)(),
    }
}

/// 提取指定叶子命令输出 JSON Schema 的一级与二级字段点路径及中文说明，供 `--fields` 动态补全使用。
#[must_use]
pub(crate) fn output_field_candidates(
    command_path: &str,
    has_target: bool,
) -> Vec<(String, Option<String>)> {
    let Ok(root_schema) = invocation_schema(command_path, has_target) else {
        return Vec::new();
    };

    collect_fields(&root_schema, MAX_COMPLETION_FIELD_DEPTH)
        .into_iter()
        .collect()
}

pub(super) fn validate_output(
    path: &str,
    command: &crate::cli::Commands,
    ctx: &AppContext<'_>,
) -> CliResult<()> {
    if ctx.output.effective_format() == crate::cli::OutputFormat::Ics && !supports_ics(path) {
        return Err(CliError::invalid_input(
            "当前命令不支持 iCalendar 输出",
            "仅 zzu eas timetable 支持 --format ics。",
        ));
    }
    if ctx.global.fields.is_empty() {
        return Ok(());
    }
    let has_target =
        matches!(command, crate::cli::Commands::Schema(args) if !args.command.is_empty());
    let schema = invocation_schema(path, has_target)?;
    let fields = collect_fields(&schema, usize::MAX);
    for raw in &ctx.global.fields {
        let field = crate::output::field_path(raw)?.join(".");
        if !fields.contains_key(&field) {
            return Err(CliError::unknown_field(
                format!("{path} 没有输出字段 {field}"),
                "请检查字段名与嵌套路径。",
            )
            .with_next_commands([format!("zzu schema {path}")]));
        }
    }
    Ok(())
}

fn collect_fields(
    root_schema: &Value,
    max_depth: usize,
) -> std::collections::BTreeMap<String, Option<String>> {
    let defs = root_schema
        .get("$defs")
        .or_else(|| root_schema.get("definitions"))
        .and_then(Value::as_object);
    let mut collector = SchemaFieldCollector {
        max_depth,
        defs,
        entries: std::collections::BTreeMap::new(),
        active_refs: Vec::new(),
    };
    collector.visit(root_schema, "", 0);
    collector.entries
}

const MAX_COMPLETION_FIELD_DEPTH: usize = 2;

struct SchemaFieldCollector<'a> {
    max_depth: usize,
    defs: Option<&'a serde_json::Map<String, Value>>,
    entries: std::collections::BTreeMap<String, Option<String>>,
    active_refs: Vec<String>,
}

impl SchemaFieldCollector<'_> {
    fn visit(&mut self, schema: &Value, prefix: &str, depth: usize) {
        if let Some(ref_target) = schema.get("$ref").and_then(Value::as_str) {
            if let Some(key) = strip_schema_ref(ref_target)
                && !self.active_refs.iter().any(|seen| seen == key)
                && let Some(target) = self.defs.and_then(|map| map.get(key))
            {
                self.active_refs.push(key.to_owned());
                self.visit(target, prefix, depth);
                self.active_refs.pop();
            }
            return;
        }

        for combinator in ["allOf", "anyOf", "oneOf"] {
            if let Some(variants) = schema.get(combinator).and_then(Value::as_array) {
                for variant in variants {
                    self.visit(variant, prefix, depth);
                }
            }
        }

        if let Some(items_schema) = schema.get("items").filter(|val| val.is_object()) {
            self.visit(items_schema, prefix, depth);
        }

        if let Some(props) = schema.get("properties").and_then(Value::as_object) {
            for (name, prop_schema) in props {
                let path = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}.{name}")
                };
                let description = extract_property_description(prop_schema, self.defs);
                self.entries.entry(path.clone()).or_insert(description);

                if depth + 1 < self.max_depth {
                    self.visit(prop_schema, &path, depth + 1);
                }
            }
        }
    }
}

fn strip_schema_ref(ref_target: &str) -> Option<&str> {
    ref_target
        .strip_prefix("#/$defs/")
        .or_else(|| ref_target.strip_prefix("#/definitions/"))
}

fn extract_property_description(
    schema: &Value,
    defs: Option<&serde_json::Map<String, Value>>,
) -> Option<String> {
    if let Some(desc) = first_description_line(schema) {
        return Some(desc);
    }
    if let Some(ref_str) = schema.get("$ref").and_then(Value::as_str)
        && let Some(key) = strip_schema_ref(ref_str)
        && let Some(target) = defs.and_then(|map| map.get(key))
    {
        return first_description_line(target);
    }
    for combinator in ["allOf", "anyOf", "oneOf"] {
        if let Some(variants) = schema.get(combinator).and_then(Value::as_array) {
            for variant in variants {
                if let Some(desc) = first_description_line(variant) {
                    return Some(desc);
                }
            }
        }
    }
    None
}

fn first_description_line(schema: &Value) -> Option<String> {
    schema
        .get("description")
        .and_then(Value::as_str)
        .and_then(|raw| raw.lines().next())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
}

#[cfg(test)]
mod tests {
    use jiff::civil::Date;
    use serde_json::{Map, json};

    use super::*;
    use crate::{
        cli::OutputFormat,
        error::{EXIT_NOT_FOUND, SanitizedRequestContext},
        session::test_util::TestHarness,
    };

    fn run_schema_json(tokens: &[&str]) -> CliResult<Value> {
        let mut harness = TestHarness::new().with_format(OutputFormat::Json);
        let mut ctx = harness.context();
        let args = SchemaArgs {
            command: tokens.iter().map(|s| (*s).to_owned()).collect(),
        };
        let result = run(&args, &mut ctx);
        drop(ctx);
        result?;
        assert!(
            harness.stderr.text().is_empty(),
            "成功执行时 stderr 必须为空"
        );
        let parsed = serde_json::from_str(&harness.stdout.text()).expect("stdout 必须为合法 JSON");
        Ok(parsed)
    }

    fn sample_date(iso: &str) -> Date {
        iso.parse().unwrap()
    }

    async fn command_output(path: &str) -> Value {
        use crate::cmd::{
            auth::tests as auth, eas::tests as eas, ecard::tests as ecard, mail::tests as mail,
            net::tests as net,
        };

        let suffix = match path {
            "auth login" | "net devices" => "--password-stdin",
            "auth sso" => "library",
            "auth trust" => "--dry-run",
            "ecard set-room" => "1-2--3-301",
            "ecard energy" => "--room 1-2--3-301",
            "ecard recharge-energy" => "--room 1-2--3-301 --amount 20 --dry-run",
            "ecard order create" => "--amount 50",
            "ecard order channels" | "ecard order open" => "--order-id ORD-1",
            "net kick" => "--session-id sess-current --password-stdin --dry-run",
            _ => "",
        };
        let mut harness = TestHarness::new()
            .with_logged_in_account("202400000001")
            .with_stdin(b"example\n");
        match path.split_whitespace().next().unwrap() {
            "auth" => auth::seed_contract(&harness),
            "eas" => eas::seed_contract(&harness),
            "ecard" => ecard::seed_contract(path, &harness),
            "mail" => mail::seed_contract(&harness),
            "net" => net::seed_contract(&harness),
            "schema" => {}
            other => panic!("missing contract fixture for {other}"),
        }
        harness
            .dispatch_json(&format!("--json -a 202400000001 {path} {suffix}"))
            .await
            .unwrap_or_else(|error| panic!("{path}: {error:?}"))
    }

    fn inject_unknown_field(sample: &Value) -> Value {
        let mut mutated = sample.clone();
        match &mut mutated {
            Value::Object(map) => {
                map.insert("__unknownExtraField".to_owned(), Value::Bool(true));
            }
            Value::Array(items) => {
                if let Some(Value::Object(first)) = items.first_mut() {
                    first.insert("__unknownExtraField".to_owned(), Value::Bool(true));
                }
            }
            _ => panic!("JSON 契约顶层载荷必须为对象或对象数组"),
        }
        mutated
    }

    fn corrupt_first_field_type(sample: &Value) -> Value {
        let mut mutated = sample.clone();
        let target_map: &mut Map<String, Value> = match &mut mutated {
            Value::Object(map) => map,
            Value::Array(items) => items
                .first_mut()
                .and_then(Value::as_object_mut)
                .expect("数组测试样例非空且首项为对象"),
            _ => panic!("JSON 契约顶层载荷必须为对象或对象数组"),
        };
        let (first_key, replacement) = {
            let (key, value) = target_map.iter().next().expect("对象至少含有一个字段");
            let wrong_value = match value {
                Value::Object(_) => Value::Array(vec![Value::Bool(true)]),
                _ => json!({"__wrongType": true}),
            };
            (key.clone(), wrong_value)
        };
        target_map.insert(first_key, replacement);
        mutated
    }

    #[test]
    fn schema_catalog_covers_every_clap_leaf_command() {
        let mut root = Cli::command();
        root.build();
        let expected_leaves = collect_leaf_commands(&root);
        assert!(!expected_leaves.is_empty());

        let catalog_json = run_schema_json(&[]).expect("export catalog json");
        let items: Vec<CommandCatalogItem> =
            serde_json::from_value(catalog_json).expect("deserialize catalog");
        let catalog_paths: Vec<&str> = items.iter().map(|item| item.command.as_str()).collect();
        let expected_paths: Vec<&str> = expected_leaves
            .iter()
            .map(|leaf| leaf.path.as_str())
            .collect();
        assert_eq!(catalog_paths, expected_paths);
    }

    #[test]
    fn schema_resolves_multi_word_single_string_and_command_aliases() {
        let multi = run_schema_json(&["eas", "timetable"]).expect("multi-word path");
        let single = run_schema_json(&["eas timetable"]).expect("single-string path");
        let with_bin_prefix = run_schema_json(&["zzu eas timetable"]).expect("fullCommand prefix");
        let with_bin_words =
            run_schema_json(&["zzu", "eas", "timetable"]).expect("multi-word zzu prefix");
        assert_eq!(multi, single);
        assert_eq!(multi, with_bin_prefix);
        assert_eq!(multi, with_bin_words);
        assert_eq!(multi["command"], "eas timetable");
        assert_eq!(multi["fullCommand"], "zzu eas timetable");

        for (alias_args, expected) in [
            (&["eas", "transcript"][..], "eas grades"),
            (&["eas transcript"][..], "eas grades"),
            (&["eas", "completion"][..], "eas plan"),
            (&["ecard", "transactions"][..], "ecard bills"),
            (&["ecard", "locations"][..], "ecard rooms"),
            (&["mail", "messages"][..], "mail list"),
        ] {
            let doc = run_schema_json(alias_args).expect("alias resolves");
            assert_eq!(doc["command"], expected);
        }

        let semester_fields: Vec<String> = output_field_candidates("eas semesters", false)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert!(semester_fields.contains(&"id".to_owned()));
        assert!(semester_fields.contains(&"nameZh".to_owned()));

        let mail_fields: Vec<String> = output_field_candidates("mail list", false)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert!(mail_fields.contains(&"totalItems".to_owned()));
        assert!(mail_fields.contains(&"items.subject".to_owned()));

        for (command, expected) in [
            ("auth sso", &["target", "url"][..]),
            ("mail open", &["target", "url"][..]),
            (
                "ecard order open",
                &["amount", "channelId", "orderId", "url"][..],
            ),
        ] {
            let fields: Vec<_> = output_field_candidates(command, false)
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            assert_eq!(fields, expected, "{command}");
        }
    }

    #[test]
    fn schema_returns_exit_code_7_with_candidates_for_unknown_or_group_paths() {
        let unknown_err = run_schema_json(&["eas", "nonexistent"]).expect_err("unknown command");
        assert_eq!(unknown_err.exit_code(), EXIT_NOT_FOUND);
        assert_eq!(unknown_err.code(), ErrorCode::NotFound);
        assert!(
            unknown_err
                .envelope()
                .next_commands
                .iter()
                .any(|cmd| cmd.starts_with("zzu schema eas"))
        );

        let bare_root_err = run_schema_json(&["zzu"]).expect_err("bare zzu prefix is not a leaf");
        assert_eq!(bare_root_err.exit_code(), EXIT_NOT_FOUND);
        assert_eq!(bare_root_err.code(), ErrorCode::NotFound);

        let group_err = run_schema_json(&["ecard", "order"]).expect_err("non-leaf group");
        assert_eq!(group_err.exit_code(), EXIT_NOT_FOUND);
        assert_eq!(group_err.code(), ErrorCode::NotFound);
        assert_eq!(
            group_err.envelope().next_commands,
            vec![
                "zzu schema ecard order config",
                "zzu schema ecard order create",
                "zzu schema ecard order channels",
                "zzu schema ecard order open",
            ]
        );

        let net_group_err = run_schema_json(&["net"]).expect_err("net is a non-leaf group");
        assert_eq!(net_group_err.exit_code(), EXIT_NOT_FOUND);
        assert_eq!(
            net_group_err.envelope().next_commands,
            vec!["zzu schema net devices", "zzu schema net kick"]
        );
    }

    #[test]
    fn schema_input_reflection_captures_flags_env_enums_and_input_json_contract() {
        let doc = run_schema_json(&["eas", "classrooms"]).expect("eas classrooms schema");
        let options = doc["input"]["options"]
            .as_array()
            .expect("options must be array");

        let account_opt = options
            .iter()
            .find(|opt| opt["long"] == "--account")
            .expect("global --account option must be reflected");
        assert_eq!(account_opt["short"], "-a");
        assert_eq!(account_opt["env"], "ZZU_ACCOUNT");
        assert_eq!(account_opt["takesValue"], true);
        assert_eq!(account_opt["isGlobal"], true);

        let output_opt = options
            .iter()
            .find(|opt| opt["long"] == "--format")
            .expect("global --format option must be reflected");
        assert_eq!(output_opt["takesValue"], true);
        let output_values = output_opt["possibleValues"]
            .as_array()
            .expect("possibleValues array");
        assert!(output_values.contains(&json!("json")));
        assert!(output_values.contains(&json!("ics")));

        // 验证 eas classrooms --input-json 的严格反序列化 Schema（含中文名称字段 campus / buildings）。
        let input_json_schema = &doc["input"]["inputJsonSchema"];
        assert!(input_json_schema.is_object());
        let validator = jsonschema::validator_for(input_json_schema).expect("compile input schema");

        let valid_input = serde_json::to_value(ClassroomsQueryInput {
            date: Some(sample_date("2026-11-27")),
            campus_id: Some(2),
            campus: Some("主校区".to_owned()),
            building_ids: vec![5],
            buildings: vec!["北1".to_owned()],
            room_type_ids: vec![],
            floors: vec![2],
            min_seats: Some(30),
            max_seats: Some(120),
            page: Some(1),
            page_size: Some(44),
            concurrency: Some(8),
            free_units: Some("1-2".to_owned()),
            free_between: None,
        })
        .expect("serialize valid input");
        assert!(
            validator.is_valid(&valid_input),
            "合法 ClassroomsQueryInput 应通过校验：{:?}",
            validator.iter_errors(&valid_input).collect::<Vec<_>>()
        );

        assert!(!validator.is_valid(&json!({"allCampuses": true})));
        let invalid_input = inject_unknown_field(&valid_input);
        assert!(
            !validator.is_valid(&invalid_input),
            "含未知字段的 --input-json 载荷必须被拒绝"
        );
    }

    fn find_option<'a>(doc: &'a Value, long: &str) -> &'a Value {
        doc["input"]["options"]
            .as_array()
            .expect("options must be array")
            .iter()
            .find(|opt| opt["long"] == long)
            .unwrap_or_else(|| panic!("命令 {} 的 input.options 缺少 {long}", doc["command"]))
    }

    #[test]
    fn schema_reflects_write_guards_and_arg_actions_across_all_leaves() {
        let mut root = Cli::command();
        root.build();
        for leaf in collect_leaf_commands(&root) {
            let parts: Vec<&str> = leaf.path.split(' ').collect();
            let doc = run_schema_json(&parts).expect("leaf schema");
            let options = doc["input"]["options"].as_array().expect("options array");
            let positionals = doc["input"]["positionals"]
                .as_array()
                .expect("positionals array");

            assert!(
                options
                    .iter()
                    .chain(positionals)
                    .all(|opt| opt["id"] != "help" && opt["id"] != "version"),
                "{} 不应混入内置 help/version",
                leaf.path
            );

            let has_yes = options.iter().any(|opt| {
                opt["long"] == "--yes" && opt["short"] == "-y" && opt["takesValue"] == false
            });
            assert_eq!(doc["hasWriteGuard"], has_yes, "{}", leaf.path);
            if has_yes {
                assert_eq!(find_option(&doc, "--dry-run")["takesValue"], false);
            }
        }

        let timetable = run_schema_json(&["eas", "timetable"]).expect("eas timetable schema");
        assert_eq!(find_option(&timetable, "--today")["takesValue"], false);
        assert_eq!(find_option(&timetable, "--today")["isGlobal"], false);
        assert_eq!(find_option(&timetable, "--json")["takesValue"], false);
        assert_eq!(find_option(&timetable, "--json")["isGlobal"], true);
        assert_eq!(find_option(&timetable, "--semester-id")["takesValue"], true);

        let classrooms = run_schema_json(&["eas", "classrooms"]).expect("eas classrooms schema");
        let building_opt = find_option(&classrooms, "--building");
        assert_eq!(building_opt["takesValue"], true);
        assert_eq!(building_opt["multiple"], true);
    }

    #[tokio::test]
    async fn current_semester_schema_checks_inline_dates_and_nested_fields() {
        let schema = serialize_schema::<CurrentSemesterOutput>().unwrap();
        assert_eq!(schema["properties"]["today"]["format"], "date");
        let validator = jsonschema::validator_for(&schema).unwrap();
        let mut sample = command_output("eas current-semester").await;
        assert!(validator.is_valid(&sample));
        sample["semester"]["unexpected"] = json!(true);
        assert!(!validator.is_valid(&sample));

        let login = serialize_schema::<AuthLoginOutput>().unwrap();
        assert_eq!(
            login["properties"]["expiresAt"]["format"],
            "zoned-date-time"
        );
    }

    #[test]
    fn error_schema_matches_the_public_error_codes_and_exit_statuses() {
        let doc = run_schema_json(&["auth", "status"]).expect("export schema");
        let schema = &doc["errorSchema"];
        let codes = schema["properties"]["code"]["enum"]
            .as_array()
            .expect("closed code enum");
        let expected = [
            ("invalid_input", 2),
            ("missing_required_input", 2),
            ("unknown_field", 2),
            ("confirmation_required", 2),
            ("not_authenticated", 3),
            ("token_expired", 3),
            ("invalid_credentials", 3),
            ("mfa_required", 4),
            ("invalid_mfa_state", 4),
            ("mfa_verification_failed", 4),
            ("timeout", 5),
            ("connection", 5),
            ("transport", 5),
            ("not_found", 7),
            ("http", 1),
            ("decode", 1),
            ("crypto", 1),
            ("remote", 1),
            ("local_io", 1),
            ("vault_error", 1),
            ("payment_outcome_unknown", 1),
        ];
        assert_eq!(codes.len(), expected.len());
        for (name, status) in expected {
            assert!(codes.iter().any(|code| code == name), "missing {name}");
            let code: ErrorCode = serde_json::from_value(json!(name)).expect("known code");
            assert_eq!(code.to_string(), name);
            assert_eq!(serde_json::to_value(code).expect("serialize code"), name);
            assert_eq!(code.exit_code(), status);
        }
    }

    #[tokio::test]
    async fn all_leaf_command_output_and_error_schemas_pass_bidirectional_jsonschema_validation() {
        let mut root = Cli::command();
        root.build();
        let leaves = collect_leaf_commands(&root);

        for leaf in leaves {
            let parts: Vec<&str> = leaf.path.split(' ').collect();
            let doc = run_schema_json(&parts).expect("export leaf schema");

            // 校验 errorSchema 对真实 CliErrorEnvelope（含/不含 request）100% 双向闭环。
            let error_validator =
                jsonschema::validator_for(&doc["errorSchema"]).expect("compile error schema");
            let err_without_req =
                serde_json::to_value(CliError::not_found("资源不存在", "请先查目录").envelope())
                    .expect("serialize error envelope");
            assert!(error_validator.is_valid(&err_without_req));
            let mut unknown = err_without_req;
            unknown["code"] = json!("unknown_error_code");
            assert!(!error_validator.is_valid(&unknown));
            assert!(serde_json::from_value::<CliErrorEnvelope>(unknown).is_err());

            let err_with_req = serde_json::to_value(
                CliError::timeout("请求超时")
                    .with_request(SanitizedRequestContext {
                        method: "GET".to_owned(),
                        url: "https://jwxt.zzu.edu.cn/api".to_owned(),
                        status_code: Some(504),
                        error_code: None,
                        response_body_bytes: Some(0),
                    })
                    .envelope(),
            )
            .expect("serialize error envelope with request");
            assert!(error_validator.is_valid(&err_with_req));
            assert!(!error_validator.is_valid(&inject_unknown_field(&err_with_req)));
            assert!(!error_validator.is_valid(&corrupt_first_field_type(&err_with_req)));

            // 校验出参 Schema。
            let sample = command_output(&leaf.path).await;
            match leaf.path.as_str() {
                "ecard recharge-energy" => assert_eq!(sample["balanceSufficient"], false),
                "net kick" => assert_eq!(sample["isCurrentMachine"], true),
                _ => {}
            }

            let output_schema = &doc["output"]["schema"];
            assert!(
                output_schema.is_object(),
                "命令 {} 必须导出非空出参 JSON Schema",
                leaf.path
            );
            let validator =
                jsonschema::validator_for(output_schema).expect("compile output schema");

            assert!(
                validator.is_valid(&sample),
                "命令 {} 的真实序列化载荷未通过 Schema 校验：errors={:?}, payload={}",
                leaf.path,
                validator.iter_errors(&sample).collect::<Vec<_>>(),
                sample
            );

            if leaf.path == "schema" {
                assert!(
                    validator.is_valid(&doc),
                    "schema 命令的出参 Schema 必须同时校验通过 CommandSchemaDocument 实例"
                );
                assert!(
                    !validator.is_valid(&inject_unknown_field(&doc)),
                    "schema 命令的出参 Schema 必须拦截带未知字段的 CommandSchemaDocument"
                );
            }

            let with_unknown = inject_unknown_field(&sample);
            assert!(
                !validator.is_valid(&with_unknown),
                "命令 {} 的 Schema 未能拦截未知字段",
                leaf.path
            );

            let with_wrong_type = corrupt_first_field_type(&sample);
            assert!(
                !validator.is_valid(&with_wrong_type),
                "命令 {} 的 Schema 未能拦截错误字段类型",
                leaf.path
            );
        }
    }
}
