//! 基于 [`clap_complete::CompleteEnv`] 的运行时动态补全引擎。
//!
//! 本模块通过环境变量 `COMPLETE=<shell>` 响应 Shell 自动补全请求，纯本地计算候选词：
//! - `zzu schema <Tab>` 按命令树逐级补全子命令路径，抵达叶子节点后自动停止；
//! - `-f` / `--format` 根据当前子命令自动过滤仅限 `eas timetable` 使用的 `ics` 格式；
//! - `--fields` 联动 [`crate::cmd::schema`] 的输出 JSON Schema，实时补全合法字段点路径；
//! - `-a` / `--account` 仅读取环境变量与 `config.toml` 中的默认账号，不读取凭据文件。

use std::{
    cell::RefCell,
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    path::PathBuf,
};

use clap::{Command, CommandFactory};
use clap_complete::{
    CompleteEnv,
    engine::{CompletionCandidate, PathCompleter, ValueCompleter},
};
#[cfg(test)]
use std::{io, path::Path};

use crate::{
    cli::Cli,
    cmd::schema::output_field_candidates,
    config::{AppPaths, EnvSnapshot, load_file_config},
};

const COMPLETE_VAR: &str = "COMPLETE";
const COMPLETE_INDEX_VAR: &str = "_CLAP_COMPLETE_INDEX";
use crate::config::DEFAULT_SELF_SERVICE_URL;

thread_local! {
    static ACTIVE_CONTEXT: RefCell<Option<CompletionContext>> = const { RefCell::new(None) };
}

/// 单次补全请求的行内上下文快照。
#[derive(Clone, Debug, Default)]
struct CompletionContext {
    /// 命令行上的全部词序列（首项通常为二进制名 `zzu`）。
    words: Vec<String>,
    /// 当前正在补全的词下标。
    target_index: usize,
    /// 当前工作目录（供自定义路径补全器对齐测试与真实进程目录）。
    current_dir: Option<PathBuf>,
    /// 当前环境变量快照（供读取 `ZZU_ACCOUNT` 与配置目录覆盖）。
    env: EnvSnapshot,
}

impl CompletionContext {
    fn from_process_env() -> Self {
        let raw_args: Vec<OsString> = std::env::args_os().collect();
        let index_override = std::env::var(COMPLETE_INDEX_VAR)
            .ok()
            .and_then(|raw| raw.parse::<usize>().ok());
        let current_dir = std::env::current_dir().ok();
        Self::from_raw_invocation(
            &raw_args,
            index_override,
            current_dir,
            EnvSnapshot::from_process(),
        )
    }

    fn from_raw_invocation(
        raw_args: &[OsString],
        index_override: Option<usize>,
        current_dir: Option<PathBuf>,
        env: EnvSnapshot,
    ) -> Self {
        let words_start = raw_args
            .iter()
            .skip(1)
            .position(|arg| arg == "--")
            .map_or(raw_args.len(), |pos| pos + 2);
        let mut words: Vec<String> = raw_args[words_start..]
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        let target_index = if let Some(idx) = index_override {
            if words.len() == idx {
                words.push(String::new());
            }
            idx
        } else {
            words.len().saturating_sub(1)
        };

        Self {
            words,
            target_index,
            current_dir,
            env,
        }
    }

    fn current_word(&self) -> Option<&str> {
        self.words.get(self.target_index).map(String::as_str)
    }
}

struct ContextGuard {
    previous: Option<CompletionContext>,
}

impl ContextGuard {
    fn install(context: CompletionContext) -> Self {
        let previous = ACTIVE_CONTEXT.with(|slot| slot.borrow_mut().replace(context));
        Self { previous }
    }
}

impl Drop for ContextGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        ACTIVE_CONTEXT.with(|slot| {
            *slot.borrow_mut() = previous;
        });
    }
}

fn with_active_context<R>(f: impl FnOnce(Option<&CompletionContext>) -> R) -> R {
    ACTIVE_CONTEXT.with(|slot| {
        let borrowed = slot.borrow();
        f(borrowed.as_ref())
    })
}

/// 检查并响应 `COMPLETE=<shell>` 动态补全环境变量。
///
/// 若当前进程未设置有效的 `COMPLETE` 环境变量，函数立即无副作用返回；若命中注册或补全请求，
/// 则直接向标准输出写出结果并结束进程。
pub(crate) fn complete_from_env() {
    let Some(shell) = std::env::var_os(COMPLETE_VAR) else {
        return;
    };
    if shell.is_empty() || shell == "0" {
        return;
    }

    let _guard = ContextGuard::install(CompletionContext::from_process_env());
    CompleteEnv::with_factory(|| crate::cli::build_command(Cli::command()))
        .var(COMPLETE_VAR)
        .complete();
}

/// 在显式词序列与隔离环境快照下计算动态补全候选列表。
///
/// 供单元测试与集成验证直接驱动补全引擎，不读写宿主环境变量。
///
/// # Errors
///
/// 当目标光标下标越界或底层补全引擎无法解析命令行词法时，返回 [`io::Error`]。
#[cfg(test)]
pub(crate) fn complete_tokens<I, S>(
    words: I,
    target_index: usize,
    current_dir: Option<&Path>,
    env: &EnvSnapshot,
) -> io::Result<Vec<CompletionCandidate>>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let os_words: Vec<OsString> = words.into_iter().map(Into::into).collect();
    let string_words: Vec<String> = os_words
        .iter()
        .map(|item| item.to_string_lossy().into_owned())
        .collect();
    let _guard = ContextGuard::install(CompletionContext {
        words: string_words,
        target_index,
        current_dir: current_dir.map(Path::to_path_buf),
        env: env.clone(),
    });

    let mut command = crate::cli::build_command(Cli::command());
    clap_complete::engine::complete(&mut command, os_words, target_index, current_dir)
}

// ---------------------------------------------------------------------------
// 命令行结构轻量扫描：识别当前激活的子命令路径与光标前位置参数
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct ScannedLine {
    /// 规范化子命令路径片段（如 `["eas", "timetable"]`）。
    canonical_subcommands: Vec<String>,
    /// 当前子命令下位于光标之前的位置参数列表。
    positionals_before_cursor: Vec<String>,
}

impl ScannedLine {
    fn command_path(&self) -> String {
        self.canonical_subcommands.join(" ")
    }
}

pub(crate) fn diagnostic_command(args: &[OsString]) -> String {
    let words = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let path = scan_words(&build_root_command(), &words, words.len()).command_path();
    format!("zzu {path}").trim_end().to_owned()
}

fn scan_active_line(root: &Command) -> ScannedLine {
    with_active_context(|ctx| {
        let Some(ctx) = ctx else {
            return ScannedLine::default();
        };
        scan_words(root, &ctx.words, ctx.target_index)
    })
}

fn scan_words(root: &Command, words: &[String], target_index: usize) -> ScannedLine {
    if words.len() <= 1 {
        return ScannedLine::default();
    }

    let mut current_cmd = root;
    let mut canonical_subcommands = Vec::new();
    let mut positionals_before_cursor = Vec::new();
    let mut is_skipping_opt_value = false;
    let mut is_after_escape = false;

    for (idx, word) in words.iter().enumerate().skip(1) {
        if idx == target_index {
            is_skipping_opt_value = false;
            continue;
        }
        if is_skipping_opt_value {
            is_skipping_opt_value = false;
            continue;
        }
        if !is_after_escape && word == "--" {
            is_after_escape = true;
            continue;
        }
        if !is_after_escape && let Some(consumes_next) = classify_option_token(current_cmd, word) {
            is_skipping_opt_value = consumes_next;
            continue;
        }
        if !is_after_escape && let Some(sub) = find_visible_or_alias_subcommand(current_cmd, word) {
            canonical_subcommands.push(sub.get_name().to_owned());
            current_cmd = sub;
            positionals_before_cursor.clear();
            continue;
        }
        if idx < target_index {
            positionals_before_cursor.push(word.clone());
        }
    }

    ScannedLine {
        canonical_subcommands,
        positionals_before_cursor,
    }
}

/// 若 `word` 为短选项或长选项则返回 `Some(是否消耗下一个独立词作为参数值)`，否则返回 `None`。
fn classify_option_token(cmd: &Command, word: &str) -> Option<bool> {
    if let Some(rest) = word.strip_prefix("--") {
        if rest.is_empty() {
            return None;
        }
        if rest.contains('=') {
            return Some(false);
        }
        let should_consume_next = cmd.get_arguments().any(|arg| {
            arg.get_num_args().is_some_and(|range| range.takes_values())
                && arg
                    .get_long_and_visible_aliases()
                    .into_iter()
                    .flatten()
                    .chain(arg.get_aliases().into_iter().flatten())
                    .any(|name| name == rest)
        });
        return Some(should_consume_next);
    }

    let cluster = word.strip_prefix('-')?;
    if cluster.is_empty() {
        return None;
    }

    let mut chars = cluster.chars();
    while let Some(flag) = chars.next() {
        if flag == '=' {
            return Some(false);
        }
        let matching = cmd.get_arguments().find(|arg| {
            arg.get_short_and_visible_aliases()
                .into_iter()
                .flatten()
                .any(|short| short == flag)
        });
        if let Some(arg) = matching
            && arg.get_num_args().is_some_and(|range| range.takes_values())
        {
            let should_consume_next = chars.as_str().is_empty();
            return Some(should_consume_next);
        }
    }
    Some(false)
}

fn find_visible_or_alias_subcommand<'a>(parent: &'a Command, token: &str) -> Option<&'a Command> {
    parent.get_subcommands().find(|sub| {
        sub.get_name() != "help"
            && (sub.get_name() == token || sub.get_all_aliases().any(|alias| alias == token))
    })
}

fn build_root_command() -> Command {
    crate::cli::build_command(Cli::command())
}

// ---------------------------------------------------------------------------
// 各参数专属动态候选生成器（供 `src/cli.rs` 通过 `#[arg(add = ...)]` 挂载）
// ---------------------------------------------------------------------------

/// 根据当前子命令过滤 `-f` / `--format` 的可选输出格式。
///
/// 仅当命令尚未选定或目标为 `eas timetable` 时开放 `ics` 格式，避免在其他命令上诱导用户报错。
#[must_use]
pub(crate) fn output_format_candidates() -> Vec<CompletionCandidate> {
    let root = build_root_command();
    let path = scan_active_line(&root).command_path();

    let is_ics_allowed = crate::cmd::schema::offers_ics(&root, &path);
    let mut candidates = vec![
        candidate("plain", "无表头 TSV"),
        candidate("table", "终端自适应对齐表格"),
        candidate("json", "紧凑 UTF-8 JSON"),
        candidate("ndjson", "顶层数组逐元素一行，其他值整体一行"),
        candidate("md", "GitHub Flavored Markdown 表格"),
    ];
    if is_ics_allowed {
        candidates.push(candidate(
            "ics",
            "RFC 5545 iCalendar 日历文本（仅限 eas timetable）",
        ));
    }
    candidates
}

/// 基于当前叶子子命令的 JSON Schema 动态补全 `--fields` 点路径，并排除同列表中已选字段。
#[must_use]
pub(crate) fn fields_candidates() -> Vec<CompletionCandidate> {
    let root = build_root_command();
    let line = scan_active_line(&root);
    let path = line.command_path();
    if path.is_empty() {
        return Vec::new();
    }

    let already_selected = extract_selected_comma_items();
    output_field_candidates(&path, !line.positionals_before_cursor.is_empty())
        .into_iter()
        .filter(|(field, _)| !already_selected.contains(field.as_str()))
        .map(|(field, desc)| {
            let mut item = CompletionCandidate::new(field);
            if let Some(help) = desc {
                item = item.help(Some(help.into()));
            }
            item
        })
        .collect()
}

fn extract_selected_comma_items() -> BTreeSet<String> {
    with_active_context(|ctx| {
        let Some(raw) = ctx.and_then(CompletionContext::current_word) else {
            return BTreeSet::new();
        };
        let value_part = raw.strip_prefix("--fields=").unwrap_or(raw);
        let Some((prefix, _)) = value_part.rsplit_once(',') else {
            return BTreeSet::new();
        };
        prefix
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    })
}

/// 补全 `-a` / `--account` 账号候选：仅读取环境变量 `ZZU_ACCOUNT` 与 `config.toml` 默认账号，不读取 `vault.json`。
#[must_use]
pub(crate) fn account_candidates() -> Vec<CompletionCandidate> {
    let env = with_active_context(|ctx| {
        ctx.map_or_else(EnvSnapshot::from_process, |active| active.env.clone())
    });

    let mut seen = BTreeSet::new();
    let mut candidates = Vec::new();

    if let Some(env_account) = env
        .account
        .as_deref()
        .map(str::trim)
        .filter(|val| !val.is_empty())
        && seen.insert(env_account.to_owned())
    {
        candidates.push(candidate(env_account, "环境变量 ZZU_ACCOUNT 指定的账号"));
    }

    let config_dir = with_active_context(|ctx| {
        let active = ctx?;
        let args: Vec<OsString> = active
            .words
            .iter()
            .take(active.target_index)
            .map(Into::into)
            .collect();
        crate::extract_config_dir_from_args(&args)
    });
    if let Ok(paths) = AppPaths::resolve_with_env(config_dir.as_deref(), &env)
        && let Ok(file_cfg) = load_file_config(&paths.config_file())
        && let Some(default_acc) = file_cfg
            .default_account
            .as_deref()
            .map(str::trim)
            .filter(|val| !val.is_empty())
        && seen.insert(default_acc.to_owned())
    {
        candidates.push(candidate(default_acc, "配置文件 config.toml 中的默认账号"));
    }

    candidates
}

/// 为 `zzu schema [command...]` 逐级补全子命令路径，抵达叶子命令后返回空列表。
#[must_use]
pub(crate) fn schema_command_candidates() -> Vec<CompletionCandidate> {
    let root = build_root_command();
    let scanned = scan_active_line(&root);

    let mut tokens: &[String] = &scanned.positionals_before_cursor;
    if tokens.first().is_some_and(|first| first == "zzu") {
        tokens = &tokens[1..];
    }

    let mut node = &root;
    for token in tokens {
        let Some(child) = find_visible_or_alias_subcommand(node, token) else {
            return Vec::new();
        };
        node = child;
    }

    node.get_subcommands()
        .filter(|sub| sub.get_name() != "help" && !sub.is_hide_set())
        .map(|sub| {
            let mut item = CompletionCandidate::new(sub.get_name());
            if let Some(about) = sub.get_about() {
                item = item.help(Some(about.clone()));
            }
            item
        })
        .collect()
}

/// 为 `zzu eas timetable --week` 提供 `current` 与常用教学周次候选。
#[must_use]
pub(crate) fn week_candidates() -> Vec<CompletionCandidate> {
    let mut items = Vec::with_capacity(21);
    items.push(candidate("current", "当前公历日期对应的教学周"));
    for week in 1..=20_u8 {
        items.push(
            CompletionCandidate::new(week.to_string())
                .help(Some(format!("第 {week} 教学周").into()))
                .display_order(Some(usize::from(week))),
        );
    }
    items
}

/// 为 `zzu eas classrooms --campus` 提供郑州大学四大校区中文名称候选。
#[must_use]
pub(crate) fn campus_candidates() -> Vec<CompletionCandidate> {
    vec![
        candidate("主校区", "郑州大学主校区（高新区科学大道 100 号）"),
        candidate("南校区", "郑州大学南校区（二七区大学北路 75 号）"),
        candidate("北校区", "郑州大学北校区（金水区文化路 97 号）"),
        candidate("东校区", "郑州大学东校区（二七区大学北路 40 号）"),
    ]
}

/// 为 `zzu eas classrooms --free-units` 提供标准两节连排与半日大节区间候选。
#[must_use]
pub(crate) fn free_units_candidates() -> Vec<CompletionCandidate> {
    vec![
        candidate("1-2", "上午第 1～2 节"),
        candidate("3-4", "上午第 3～4 节"),
        candidate("5-6", "下午第 5～6 节"),
        candidate("7-8", "下午第 7～8 节"),
        candidate("9-10", "晚间第 9～10 节"),
        candidate("1-4", "整个上午（第 1～4 节）"),
        candidate("5-8", "整个下午（第 5～8 节）"),
    ]
}

/// 为 `zzu ecard` 充值命令的 `--amount` 提供常用整数面额提示。
#[must_use]
pub(crate) fn recharge_amount_candidates() -> Vec<CompletionCandidate> {
    [10_u32, 20, 30, 50, 100, 200]
        .into_iter()
        .enumerate()
        .map(|(order, amount)| {
            CompletionCandidate::new(amount.to_string())
                .help(Some(format!("充值 {amount} 元").into()))
                .display_order(Some(order))
        })
        .collect()
}

/// 为 `zzu net` 子命令的 `--self-service-url` 提供校内默认自助服务地址候选。
#[must_use]
pub(crate) fn self_service_url_candidates() -> Vec<CompletionCandidate> {
    vec![candidate(
        DEFAULT_SELF_SERVICE_URL,
        "校园网自助服务默认内网地址",
    )]
}

/// 为 `zzu eas classrooms --input-json` 提供标准输入 `-` 与 `@文件路径` 动态补全。
pub(crate) fn complete_input_json(current: &OsStr) -> Vec<CompletionCandidate> {
    let lossy = current.to_string_lossy();
    if let Some(path_part) = lossy.strip_prefix('@') {
        let active_dir =
            with_active_context(|ctx| ctx.and_then(|active| active.current_dir.clone()));
        let mut completer = PathCompleter::file();
        if let Some(dir) = active_dir {
            completer = completer.current_dir(dir);
        }
        return completer
            .complete(OsStr::new(path_part))
            .into_iter()
            .map(|item| item.add_prefix("@"))
            .collect();
    }

    let mut out = Vec::new();
    if "-".starts_with(lossy.as_ref()) {
        out.push(candidate("-", "从标准输入读取 JSON 查询参数"));
    }
    if "@".starts_with(lossy.as_ref()) {
        out.push(candidate(
            "@",
            "从本地 JSON 文件读取查询参数（如 @query.json）",
        ));
    }
    out
}

fn candidate(value: impl Into<OsString>, help: &'static str) -> CompletionCandidate {
    CompletionCandidate::new(value).help(Some(help.into()))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    fn candidate_values(items: &[CompletionCandidate]) -> Vec<String> {
        items
            .iter()
            .map(|item| item.get_value().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn top_level_and_positional_enum_completions_work_across_subcommands() {
        let env = EnvSnapshot::default();
        let top = complete_tokens(["zzu", ""], 1, None, &env).expect("complete top-level");
        let top_vals = candidate_values(&top);
        for domain in ["auth", "eas", "ecard", "mail", "net", "schema"] {
            assert!(
                top_vals.contains(&domain.to_owned()),
                "缺少顶层命令 {domain}"
            );
        }

        let sso = complete_tokens(["zzu", "auth", "sso", ""], 3, None, &env)
            .expect("complete positional enum");
        let sso_vals = candidate_values(&sso);
        for target in ["email", "library", "eas", "ecard"] {
            assert!(
                sso_vals.contains(&target.to_owned()),
                "缺少 SSO 目标 {target}"
            );
        }
    }

    #[test]
    fn schema_subcommand_completes_command_tree_step_by_step_and_stops_at_leaf() {
        let temp = TempDir::new().expect("temp dir");
        fs::write(temp.path().join("local_noise.txt"), "noise").expect("seed file");
        let env = EnvSnapshot::default();

        // 第一级：zzu schema <Tab>
        let root_items = complete_tokens(["zzu", "schema", ""], 2, Some(temp.path()), &env)
            .expect("schema root");
        let root_vals = candidate_values(&root_items);
        assert!(root_vals.contains(&"eas".to_owned()));
        assert!(root_vals.contains(&"ecard".to_owned()));
        assert!(!root_vals.contains(&"local_noise.txt".to_owned()));

        // 第二级：zzu schema eas <Tab>
        let eas_items = complete_tokens(["zzu", "schema", "eas", ""], 3, Some(temp.path()), &env)
            .expect("schema eas");
        let eas_vals = candidate_values(&eas_items);
        assert!(eas_vals.contains(&"timetable".to_owned()));
        assert!(eas_vals.contains(&"classrooms".to_owned()));
        assert!(!eas_vals.contains(&"balance".to_owned()));

        // 第三级嵌套分组：zzu schema ecard order <Tab>
        let order_items = complete_tokens(
            ["zzu", "schema", "ecard", "order", ""],
            4,
            Some(temp.path()),
            &env,
        )
        .expect("schema ecard order");
        let order_vals = candidate_values(&order_items);
        assert!(order_vals.contains(&"create".to_owned()));
        assert!(order_vals.contains(&"channels".to_owned()));

        // 抵达叶子命令后不再继续补全本地文件或其他词：zzu schema eas timetable <Tab>
        let leaf_items = complete_tokens(
            ["zzu", "schema", "eas", "timetable", ""],
            4,
            Some(temp.path()),
            &env,
        )
        .expect("schema leaf");
        let leaf_vals = candidate_values(&leaf_items);
        assert!(
            !leaf_vals.iter().any(|val| !val.starts_with('-')),
            "叶子命令后不应再补全非选项位置词：{leaf_vals:?}"
        );
    }

    #[test]
    fn output_format_filters_ics_by_active_subcommand_even_when_placed_before_subcommand() {
        let env = EnvSnapshot::default();

        let balance_out =
            complete_tokens(["zzu", "ecard", "balance", "-f", ""], 4, None, &env).expect("balance");
        let balance_vals = candidate_values(&balance_out);
        assert!(balance_vals.contains(&"json".to_owned()));
        assert!(balance_vals.contains(&"table".to_owned()));
        assert!(
            !balance_vals.contains(&"ics".to_owned()),
            "非课表命令不应提示 ics：{balance_vals:?}"
        );

        let timetable_out = complete_tokens(["zzu", "eas", "timetable", "-f", ""], 4, None, &env)
            .expect("timetable");
        assert!(candidate_values(&timetable_out).contains(&"ics".to_owned()));

        let prefix_timetable =
            complete_tokens(["zzu", "-f", "", "eas", "timetable"], 2, None, &env)
                .expect("prefix -f before eas timetable");
        assert!(candidate_values(&prefix_timetable).contains(&"ics".to_owned()));
    }

    #[tokio::test]
    async fn schema_candidates_follow_the_selected_output() {
        for (args, expected) in [
            (vec!["zzu", "schema", "--fields", ""], false),
            (
                vec!["zzu", "schema", "auth", "logout", "--fields", ""],
                true,
            ),
        ] {
            let items =
                complete_tokens(args.clone(), args.len() - 1, None, &EnvSnapshot::default())
                    .unwrap();
            let names = candidate_values(&items);
            assert!(names.iter().any(|name| name == "command"));
            assert_eq!(names.iter().any(|name| name == "output"), expected);
            let invocation = format!("{} {}", args[1..args.len() - 1].join(" "), names.join(","));
            crate::session::test_util::TestHarness::new()
                .dispatch_json(&invocation)
                .await
                .unwrap();
        }
    }

    #[test]
    fn fields_completer_suggests_schema_dot_paths_and_supports_comma_lists() {
        let env = EnvSnapshot::default();

        let status_fields =
            complete_tokens(["zzu", "auth", "status", "--fields", ""], 4, None, &env)
                .expect("status fields");
        let status_vals = candidate_values(&status_fields);
        assert!(status_vals.contains(&"loggedIn".to_owned()));
        assert!(status_vals.contains(&"tokenState".to_owned()));

        let comma_fields = complete_tokens(
            ["zzu", "auth", "status", "--fields", "loggedIn,tok"],
            4,
            None,
            &env,
        )
        .expect("comma status fields");
        assert_eq!(
            candidate_values(&comma_fields),
            vec!["loggedIn,tokenState".to_owned()]
        );

        let nested_mail = complete_tokens(
            ["zzu", "mail", "list", "--fields", "items.sub"],
            4,
            None,
            &env,
        )
        .expect("nested mail fields");
        assert_eq!(
            candidate_values(&nested_mail),
            vec!["items.subject".to_owned()]
        );

        // 子命令可见别名（eas transcript -> eas grades）与已选字段去重均正常工作。
        let alias_fields = complete_tokens(
            ["zzu", "eas", "transcript", "--fields", "gpa,"],
            4,
            None,
            &env,
        )
        .expect("alias grades fields");
        let alias_vals = candidate_values(&alias_fields);
        assert!(alias_vals.contains(&"gpa,grades.courseNameZh".to_owned()));
        assert!(!alias_vals.contains(&"gpa,gpa".to_owned()));
    }

    #[test]
    fn value_hints_and_domain_completers_avoid_spurious_file_completions() {
        let temp = TempDir::new().expect("temp dir");
        let sub_dir = temp.path().join("conf_sub");
        fs::create_dir(&sub_dir).expect("create subdir");
        let json_file = temp.path().join("query.json");
        fs::write(&json_file, "{}").expect("write json file");
        fs::write(
            temp.path().join("config.toml"),
            "default_account = \"202400009999\"\n",
        )
        .expect("write config.toml");

        let env = EnvSnapshot {
            config_dir: Some(temp.path().to_path_buf()),
            ..EnvSnapshot::default()
        };

        // 1. --account 读取 config.toml 默认账号，不回退补全目录下的普通文件。
        let accounts =
            complete_tokens(["zzu", "--account", ""], 2, Some(temp.path()), &env).expect("account");
        assert_eq!(candidate_values(&accounts), vec!["202400009999".to_owned()]);

        let override_dir = temp.path().join("conf_sub");
        fs::write(
            override_dir.join("config.toml"),
            "default_account = 'other'",
        )
        .unwrap();
        let result = complete_tokens(
            [
                "zzu",
                "--config-dir",
                override_dir.to_str().unwrap(),
                "--account",
                "",
            ],
            4,
            None,
            &env,
        )
        .unwrap();
        assert_eq!(candidate_values(&result), ["other"]);

        // 2. --timeout-ms（数值参数）返回空候选，不回退补全工作目录文件。
        let timeouts = complete_tokens(["zzu", "--timeout-ms", ""], 2, Some(temp.path()), &env)
            .expect("timeout");
        assert_eq!(timeouts, Vec::new(), "数值参数不应补全文件：{timeouts:?}");

        // 3. --config-dir 仅补全目录，不补全 query.json 等普通文件。
        let dirs = complete_tokens(["zzu", "--config-dir", ""], 2, Some(temp.path()), &env)
            .expect("config-dir");
        let dir_vals = candidate_values(&dirs);
        assert!(dir_vals.iter().any(|val| val.contains("conf_sub")));
        assert!(!dir_vals.iter().any(|val| val.contains("query.json")));

        // 4. --input-json 支持 `-`、`@` 引导及 `@文件路径` 补全。
        let input_root = complete_tokens(
            ["zzu", "eas", "classrooms", "--input-json", ""],
            4,
            Some(temp.path()),
            &env,
        )
        .expect("input-json root");
        assert_eq!(
            candidate_values(&input_root),
            vec!["-".to_owned(), "@".to_owned()]
        );

        let input_at = complete_tokens(
            ["zzu", "eas", "classrooms", "--input-json", "@qu"],
            4,
            Some(temp.path()),
            &env,
        )
        .expect("input-json @qu");
        assert_eq!(candidate_values(&input_at), vec!["@query.json".to_owned()]);

        // 5. 领域预设候选（--week、--campus、--amount）正常工作。
        let weeks = complete_tokens(["zzu", "eas", "timetable", "--week", "cur"], 4, None, &env)
            .expect("weeks");
        assert_eq!(candidate_values(&weeks), vec!["current".to_owned()]);

        let campuses = complete_tokens(["zzu", "eas", "classrooms", "--campus", ""], 4, None, &env)
            .expect("campuses");
        assert!(candidate_values(&campuses).contains(&"主校区".to_owned()));
    }
}
