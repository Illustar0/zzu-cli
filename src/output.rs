//! 双模态输出引擎、标准流分离、字段投影与交互提问。
//!
//! [`OutputEngine`] 负责渲染输出，交互提问由 [`Prompter`] 处理。
//! - 任何非零退出码下，`stdout` 保持 0 字节输出，错误信息统一路由至 `stderr`。
//! - 非 TTY 或结构化模式下自动输出紧凑 UTF-8 JSON（及 `CliErrorEnvelope`）。
//! - `--fields` 实施严格字段投影并在顶层未知字段时以退出码 `2` 快速拦截。

#[cfg(test)]
use std::sync::{Arc, Mutex};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    io::{self, BufRead, BufReader, IsTerminal, Write},
};

use anstream::{AutoStream, ColorChoice, adapter::StripBytes};
use jiff::{ZonedDateTime, tz::TimeZone};
use owo_colors::OwoColorize;
use secrecy::SecretString;
use serde::Serialize;
use serde_json::{Map, Value};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zeroize::Zeroizing;

use crate::{
    cli::{OutputFormat, WebUrlOutput},
    config::AppConfig,
    error::{CliError, CliResult, ErrorCode},
    vault::read_secret_from_reader,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum Shape {
    #[default]
    List,
    Detail,
    Receipt(String),
    Link(String),
}

/// 表格渲染的纯数据描述，由各子命令通过惰性闭包按需构建。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct HumanView {
    shape: Shape,
    right_columns: Vec<usize>,
    /// 列标题列表。
    pub(crate) headers: Vec<String>,
    /// 表格数据行（每行单元格按列序排列）。
    pub(crate) rows: Vec<Vec<String>>,
    /// 可选表头摘要标题（非空表格时渲染在表格上方）。
    pub(crate) title: Option<String>,
    /// 可选表尾摘要脚注（非空表格时渲染在表格下方）。
    pub(crate) footer: Option<String>,
    /// 按优先级争取完整宽度的列。
    pub(crate) preferred_columns: Vec<usize>,
    /// 当 `rows` 为空时在人类可读模式下展示的友好提示。
    pub(crate) empty_message: Option<String>,
}

impl HumanView {
    pub(crate) fn detail() -> Self {
        Self {
            shape: Shape::Detail,
            ..Self::new(["项目", "内容"])
        }
    }

    pub(crate) fn receipt(
        message: impl Into<String>,
        fields: impl IntoIterator<Item = String>,
    ) -> Self {
        Self {
            shape: Shape::Receipt(message.into()),
            ..Self::default()
        }
        .with_row(fields)
    }

    pub(crate) fn link(label: impl Into<String>, url: &str) -> Self {
        Self {
            shape: Shape::Link(label.into()),
            ..Self::default()
        }
        .with_row([url])
    }

    fn message(&self) -> Option<String> {
        match &self.shape {
            Shape::Receipt(text) => Some(text.clone()),
            Shape::Link(label) => Some(format!("{label}\n{}", self.rows[0][0])),
            _ if self.rows.is_empty() => self.empty_message.clone(),
            _ => None,
        }
    }

    pub(crate) fn align_right(mut self, columns: impl IntoIterator<Item = usize>) -> Self {
        self.right_columns = columns.into_iter().collect();
        self
    }

    /// 创建带有指定列标题的空表格描述。
    #[must_use]
    pub(crate) fn new<I, S>(headers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            headers: headers.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    /// 追加单行单元格数据。
    pub(crate) fn push_row<I, S>(&mut self, row: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.rows.push(row.into_iter().map(Into::into).collect());
    }

    /// 链式追加单行单元格数据。
    #[must_use]
    pub(crate) fn with_row<I, S>(mut self, row: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.push_row(row);
        self
    }

    /// 链式设置表头摘要标题。
    #[must_use]
    pub(crate) fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// 链式设置表尾摘要脚注。
    #[must_use]
    pub(crate) fn with_footer(mut self, footer: impl Into<String>) -> Self {
        self.footer = Some(footer.into());
        self
    }

    /// 链式设置不可折行的列索引集合（如日期、时间段、节次、金额与状态列）。
    #[must_use]
    pub(crate) fn with_preferred_columns<I>(mut self, columns: I) -> Self
    where
        I: IntoIterator<Item = usize>,
    {
        self.preferred_columns = columns.into_iter().collect();
        self
    }

    /// 设置数据为空时的提示文案。
    #[must_use]
    pub(crate) fn with_empty_message(mut self, message: impl Into<String>) -> Self {
        self.empty_message = Some(message.into());
        self
    }
}

/// 将带时区时间戳统一转换至上海时区（回退固定东八区）并格式化为 `YYYY-MM-DD HH:MM`。
#[must_use]
pub(crate) fn format_zoned_min(zoned: &ZonedDateTime) -> String {
    to_shanghai_zoned(zoned)
        .strftime("%Y-%m-%d %H:%M")
        .to_string()
}

/// 将带时区时间戳统一转换至上海时区（回退固定东八区）并格式化为 `YYYY-MM-DD HH:MM:SS`。
#[must_use]
pub(crate) fn format_zoned_sec(zoned: &ZonedDateTime) -> String {
    to_shanghai_zoned(zoned)
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

fn to_shanghai_zoned(zoned: &ZonedDateTime) -> ZonedDateTime {
    let shanghai =
        TimeZone::get("Asia/Shanghai").unwrap_or_else(|_| TimeZone::fixed(jiff::tz::offset(8)));
    zoned.with_time_zone(shanghai)
}

/// 为单点登录与网页邮箱展示目标服务和完整跳转地址。
#[must_use]
pub(crate) fn build_web_url_table(output: &WebUrlOutput) -> HumanView {
    HumanView::link(format!("目标服务  {}", output.target), &output.url)
}

/// 终端交互提问接口。
///
/// 生产交互终端使用 [`CliclackPrompter`]（全部渲染至 `stderr`）；
/// 非交互环境使用 [`NonInteractivePrompter`]（调用即刻返回退出码 `2`）；
/// 自动化测试使用 [`ScriptedPrompter`]。
pub(crate) trait Prompter: Send {
    /// 交互式读取单行普通文本输入。
    ///
    /// # Errors
    ///
    /// 非交互环境或用户取消输入时返回退出码为 `2` 的 [`CliError`]。
    fn input(&mut self, prompt: &str, placeholder: Option<&str>) -> CliResult<String>;

    /// 交互式掩码读取敏感密码（返回自动擦除的 [`SecretString`]）。
    ///
    /// # Errors
    ///
    /// 非交互环境、输入为空或用户取消时返回退出码为 `2` 的 [`CliError`]。
    fn password(&mut self, prompt: &str) -> CliResult<SecretString>;

    /// 交互式确认操作。
    ///
    /// # Errors
    ///
    /// 非交互环境或用户取消确认时返回退出码为 `2` 的 [`CliError`]。
    fn confirm(&mut self, prompt: &str, default_value: bool) -> CliResult<bool>;
}

/// 生产交互终端提示器，基于 `cliclack` 将所有交互元素渲染至 `stderr`。
#[derive(Debug, Default)]
pub(crate) struct CliclackPrompter;

impl Prompter for CliclackPrompter {
    fn input(&mut self, prompt: &str, placeholder: Option<&str>) -> CliResult<String> {
        let mut widget = cliclack::input(prompt);
        if let Some(hint) = placeholder {
            widget = widget.placeholder(hint);
        }
        widget
            .interact::<String>()
            .map_err(|err| map_prompt_io_error(&err))
    }

    fn password(&mut self, prompt: &str) -> CliResult<SecretString> {
        let raw = Zeroizing::new(
            cliclack::password(prompt)
                .mask('•')
                .interact()
                .map_err(|err| map_prompt_io_error(&err))?,
        );
        if raw.is_empty() {
            return Err(CliError::invalid_input(
                "密码不能为空",
                "请重新输入非空密码。",
            ));
        }
        Ok(SecretString::from(raw.as_str().to_owned()))
    }

    fn confirm(&mut self, prompt: &str, default_value: bool) -> CliResult<bool> {
        cliclack::confirm(prompt)
            .initial_value(default_value)
            .interact()
            .map_err(|err| map_prompt_io_error(&err))
    }
}

struct PlainTtyPrompter;

impl PlainTtyPrompter {
    fn ask(prompt: &str) -> CliResult<()> {
        let mut stderr = io::stderr().lock();
        write!(stderr, "{prompt} ")
            .and_then(|()| stderr.flush())
            .map_err(|error| map_prompt_io_error(&error))
    }
}

impl Prompter for PlainTtyPrompter {
    fn input(&mut self, prompt: &str, _: Option<&str>) -> CliResult<String> {
        Self::ask(prompt)?;
        let mut line = String::new();
        io::stdin()
            .read_line(&mut line)
            .map_err(|error| map_prompt_io_error(&error))?;
        if line.is_empty() {
            return Err(CliError::invalid_input(
                "终端输入已结束",
                "请重新运行命令。",
            ));
        }
        Ok(line.trim().to_owned())
    }

    fn password(&mut self, prompt: &str) -> CliResult<SecretString> {
        Self::ask(prompt)?;
        let secret = console::Term::stderr()
            .read_secure_line()
            .map_err(|error| map_prompt_io_error(&error))?;
        if secret.is_empty() {
            return Err(CliError::invalid_input(
                "密码不能为空",
                "请重新输入非空密码。",
            ));
        }
        Ok(SecretString::from(secret))
    }

    fn confirm(&mut self, prompt: &str, default_value: bool) -> CliResult<bool> {
        let choices = if default_value { "[Y/n]" } else { "[y/N]" };
        let answer = self.input(&format!("{prompt} {choices}"), None)?;
        match answer.to_ascii_lowercase().as_str() {
            "" => Ok(default_value),
            "y" | "yes" => Ok(true),
            "n" | "no" => Ok(false),
            _ => Err(CliError::invalid_input(
                "无法识别确认选项",
                "请输入 y 或 n。",
            )),
        }
    }
}

fn map_prompt_io_error(error: &io::Error) -> CliError {
    CliError::invalid_input(
        format!("交互输入已取消或终端不可读：{error}"),
        "在非交互环境中请改用显式命令行参数、环境变量文件或 --yes 标志。",
    )
}

/// 非交互环境下的提示器，调用时立即返回退出码 `2`。
#[derive(Debug, Default)]
pub(crate) struct NonInteractivePrompter;

impl Prompter for NonInteractivePrompter {
    fn input(&mut self, prompt: &str, _placeholder: Option<&str>) -> CliResult<String> {
        Err(CliError::missing_required_input(
            format!("非交互模式无法提示输入：{prompt}"),
            "请通过命令行参数或环境变量提供所需输入，或在交互终端运行。",
        ))
    }

    fn password(&mut self, prompt: &str) -> CliResult<SecretString> {
        Err(CliError::missing_required_input(
            format!("非交互模式无法提示输入密码：{prompt}"),
            "请通过 --password-stdin、--payment-password-stdin 或对应的密码文件环境变量提供密码。",
        )
        .with_human_action_required(true))
    }

    fn confirm(&mut self, prompt: &str, _default_value: bool) -> CliResult<bool> {
        Err(CliError::confirmation_required(
            format!("非交互模式执行此操作需要 --yes：{prompt}"),
            "已核对操作范围时可直接传入 --yes，否则建议先用 --dry-run 预演。",
        ))
    }
}

/// 自动化测试专用的脚本化提示器，按 FIFO 顺序返回预设交互答复。
#[derive(Debug, Default)]
#[cfg(test)]
pub(crate) struct ScriptedPrompter {
    inputs: Vec<String>,
    passwords: Vec<SecretString>,
    confirms: Vec<bool>,
}

#[cfg(test)]
impl ScriptedPrompter {
    /// 创建空脚本提示器。
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 预设下一次文本输入答复。
    #[must_use]
    pub(crate) fn with_input(mut self, value: impl Into<String>) -> Self {
        self.inputs.push(value.into());
        self
    }

    /// 预设下一次密码输入答复。
    #[must_use]
    pub(crate) fn with_password(mut self, value: impl Into<String>) -> Self {
        self.passwords.push(SecretString::from(value.into()));
        self
    }

    /// 预设下一次确认提示的答复。
    #[must_use]
    pub(crate) fn with_confirm(mut self, is_confirmed: bool) -> Self {
        self.confirms.push(is_confirmed);
        self
    }
}

#[cfg(test)]
impl Prompter for ScriptedPrompter {
    fn input(&mut self, prompt: &str, _placeholder: Option<&str>) -> CliResult<String> {
        if self.inputs.is_empty() {
            return Err(CliError::missing_required_input(
                format!("测试脚本缺少文本输入答复：{prompt}"),
                "请通过 ScriptedPrompter::with_input 预设答复。",
            ));
        }
        Ok(self.inputs.remove(0))
    }

    fn password(&mut self, prompt: &str) -> CliResult<SecretString> {
        if self.passwords.is_empty() {
            return Err(CliError::missing_required_input(
                format!("测试脚本缺少密码输入答复：{prompt}"),
                "请通过 ScriptedPrompter::with_password 预设答复。",
            ));
        }
        Ok(self.passwords.remove(0))
    }

    fn confirm(&mut self, prompt: &str, _default_value: bool) -> CliResult<bool> {
        if self.confirms.is_empty() {
            return Err(CliError::confirmation_required(
                format!("测试脚本缺少确认答复：{prompt}"),
                "请通过 ScriptedPrompter::with_confirm 预设答复。",
            ));
        }
        Ok(self.confirms.remove(0))
    }
}

/// 输出引擎运行选项配置。
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct OutputOptions {
    /// 最终生效的输出格式。
    pub(crate) format: OutputFormat,
    /// 用户通过 `--fields` 指定的字段裁剪点路径列表。
    pub(crate) fields: Vec<String>,
    /// `stdout` 是否连接交互式终端。
    pub(crate) is_stdout_tty: bool,
    /// `stderr` 是否连接交互式终端。
    pub(crate) is_stderr_tty: bool,
    /// `stdin` 是否连接交互式终端。
    pub(crate) is_stdin_tty: bool,
    /// 是否禁用了所有交互提示。
    pub(crate) is_no_input: bool,
    /// 是否禁用了终端 ANSI 彩色。
    pub(crate) is_no_color: bool,
    /// 当前是否处于 CI 环境。
    pub(crate) is_ci: bool,
}

impl OutputOptions {
    /// 按环境变量与终端状态决定生效输出格式。
    #[must_use]
    pub(crate) const fn resolve_format(
        configured: Option<OutputFormat>,
        is_stdout_tty: bool,
    ) -> OutputFormat {
        match configured {
            Some(format) => format,
            None if is_stdout_tty => OutputFormat::Table,
            None => OutputFormat::Json,
        }
    }

    /// 判断 `stdout` 是否允许着色。
    #[must_use]
    #[cfg(test)]
    pub(crate) const fn should_use_color(&self) -> bool {
        matches!(self.color_choice(self.is_stdout_tty), ColorChoice::Always)
    }

    const fn color_choice(&self, is_tty: bool) -> ColorChoice {
        if is_tty && !self.is_no_color {
            ColorChoice::Always
        } else {
            ColorChoice::Never
        }
    }

    /// 判断 `stderr` 错误输出是否应采用结构化 JSON 信封。
    #[must_use]
    pub(crate) const fn should_emit_json_error(&self) -> bool {
        !self.is_stdout_tty || matches!(self.format, OutputFormat::Json | OutputFormat::Ndjson)
    }

    /// 判断是否允许发起终端交互提问。
    #[must_use]
    pub(crate) const fn can_prompt(&self) -> bool {
        self.is_stdin_tty && self.is_stderr_tty && !self.is_no_input && !self.is_ci
    }
}

/// 内存共享写入缓冲区，供自动化测试同时捕获并断言 `stdout` 与 `stderr` 字节流。
#[derive(Clone, Debug, Default)]
#[cfg(test)]
pub(crate) struct SharedBuffer {
    inner: Arc<Mutex<Vec<u8>>>,
}

#[cfg(test)]
impl SharedBuffer {
    /// 创建空共享字节缓冲区。
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 读取已写入的全部字节副本。
    #[must_use]
    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.inner
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// 读取已写入的 UTF-8 文本内容。
    #[must_use]
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes()).into_owned()
    }

    /// 清空已捕获内容。
    pub(crate) fn clear(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.clear();
        }
    }
}

#[cfg(test)]
impl Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("shared buffer poisoned"))?;
        guard.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 测试环境可注入的输入输出流与交互提问器集合。
#[cfg(test)]
pub(crate) struct OutputIo<'a> {
    /// 标准输入读取流（用于 `--*-stdin` 与 `--input-json -`）。
    pub(crate) stdin: Box<dyn BufRead + 'a>,
    /// 标准输出写入流（仅在退出码为 `0` 时写入业务载荷）。
    pub(crate) stdout: Box<dyn Write + 'a>,
    /// 标准错误写入流（承载错误信封与交互提示）。
    pub(crate) stderr: Box<dyn Write + 'a>,
    /// 终端交互提问器。
    pub(crate) prompter: Box<dyn Prompter + 'a>,
}

/// 统一管理标准流、格式渲染、字段裁剪与交互提问。
pub(crate) struct OutputEngine<'a> {
    options: OutputOptions,
    stdin: Box<dyn BufRead + 'a>,
    stdout: Box<dyn Write + 'a>,
    stdout_filter: Option<StripBytes>,
    stderr: Box<dyn Write + 'a>,
    prompter: Box<dyn Prompter + 'a>,
}

impl fmt::Debug for OutputEngine<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OutputEngine")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

// StripStream 的 AsLockedWrite 要求 dyn Write + 'static，借用流复用其有状态的过滤器。
#[cfg(test)]
struct PlainWriter<'a> {
    inner: Box<dyn Write + 'a>,
    filter: StripBytes,
}

#[cfg(test)]
impl Write for PlainWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for printable in self.filter.strip_next(bytes) {
            self.inner.write_all(printable)?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Unix 的标准输出会忽略 EBADF。使用文件写入器保留只读描述符的错误。
fn stdout_writer() -> Box<dyn Write> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        if let Ok(fd) = io::stdout().as_fd().try_clone_to_owned() {
            return Box::new(std::fs::File::from(fd));
        }
    }
    Box::new(io::stdout())
}

impl OutputEngine<'_> {
    /// 为真实终端进程构造输出引擎，自动探测 `stdin` / `stdout` / `stderr` 的 TTY 状态。
    #[must_use]
    pub(crate) fn for_stdio(config: &AppConfig, fields: Vec<String>) -> OutputEngine<'static> {
        let is_stdout_tty = io::stdout().is_terminal();
        let is_stderr_tty = io::stderr().is_terminal();
        let is_stdin_tty = io::stdin().is_terminal();
        let format = OutputOptions::resolve_format(config.format, is_stdout_tty);
        let options = OutputOptions {
            format,
            fields,
            is_stdout_tty,
            is_stderr_tty,
            is_stdin_tty,
            is_no_input: config.is_no_input,
            is_no_color: config.is_no_color,
            is_ci: config.is_ci,
        };
        OutputEngine::from_stdio_options(options)
    }

    pub(crate) fn from_stdio_options(options: OutputOptions) -> OutputEngine<'static> {
        let prompter: Box<dyn Prompter> = if !options.can_prompt() {
            Box::new(NonInteractivePrompter)
        } else if options.is_no_color {
            Box::new(PlainTtyPrompter)
        } else {
            Box::new(CliclackPrompter)
        };
        let stdout_choice = options.color_choice(options.is_stdout_tty);
        let stderr_choice = options.color_choice(options.is_stderr_tty);
        OutputEngine {
            options,
            stdin: Box::new(BufReader::new(io::stdin())),
            stdout: stdout_writer(),
            stdout_filter: (stdout_choice == ColorChoice::Never).then(StripBytes::new),
            stderr: Box::new(AutoStream::new(io::stderr(), stderr_choice)),
            prompter,
        }
    }
}

#[cfg(test)]
impl<'a> OutputEngine<'a> {
    /// 使用自定义流与适配器构造输出引擎（供单元测试完全注入与断言）。
    #[must_use]
    pub(crate) fn with_io(options: OutputOptions, io: OutputIo<'a>) -> Self {
        let adapt = |writer: Box<dyn Write + 'a>, is_tty| -> Box<dyn Write + 'a> {
            if options.color_choice(is_tty) == ColorChoice::Never {
                Box::new(PlainWriter {
                    inner: writer,
                    filter: StripBytes::new(),
                })
            } else {
                writer
            }
        };
        Self {
            stdout: io.stdout,
            stdout_filter: (!options.should_use_color()).then(StripBytes::new),
            stderr: adapt(io.stderr, options.is_stderr_tty),
            options,
            stdin: io.stdin,
            prompter: io.prompter,
        }
    }
}

impl OutputEngine<'_> {
    /// 从注入的 `stdin` 读取单行敏感口令（仅剥离末尾 `\r`/`\n`，保留首尾合法空格）。
    ///
    /// # Errors
    ///
    /// 标准输入读取失败时返回退出码 `1`，剥离换行后为空时返回退出码 `2`（`invalid_input`）。
    pub(crate) fn read_stdin_secret(&mut self, label: &str) -> CliResult<SecretString> {
        self.validate_password_stdin(true)?;
        read_secret_from_reader(&mut self.stdin, label)
    }

    pub(crate) fn validate_password_stdin(&self, requested: bool) -> CliResult<()> {
        if requested && self.options.is_stdin_tty {
            return Err(CliError::invalid_input(
                "拒绝从会明文回显的终端读取密码",
                "请使用管道传入密码，或移除 --password-stdin / --payment-password-stdin 并使用安全交互输入。",
            ));
        }
        Ok(())
    }

    /// 从注入的 `stdin` 读取完整 UTF-8 文本（专供 `eas classrooms --input-json -` 使用）。
    ///
    /// # Errors
    ///
    /// 读取失败时返回退出码 `1`，输入为空或仅含空白字符时返回退出码 `2`（`invalid_input`）。
    pub(crate) fn read_stdin_string(&mut self, label: &str) -> CliResult<String> {
        if self.options.is_stdin_tty {
            return Err(CliError::invalid_input(
                "--input-json - 需要重定向标准输入",
                "请使用管道或 --input-json @query.json。",
            ));
        }
        let mut content = String::new();
        self.stdin.read_to_string(&mut content).map_err(|error| {
            CliError::new(
                ErrorCode::LocalIo,
                format!("读取标准输入{label}失败：{error}"),
                "请检查管道或标准输入流是否可读。",
            )
        })?;
        if content.trim().is_empty() {
            return Err(CliError::invalid_input(
                format!("标准输入中的{label}不能为空"),
                "请向标准输入提供有效的非空内容。",
            ));
        }
        Ok(content)
    }

    /// 返回当前生效的输出格式（已按命令行标志、环境变量、配置文件与 TTY 自动决策）。
    #[must_use]
    pub(crate) const fn effective_format(&self) -> OutputFormat {
        self.options.format
    }

    /// 判断当前环境是否允许发起交互式提问（`stdin`/`stderr` 均为 TTY 且未设 `--no-input` 或 `CI`）。
    #[must_use]
    pub(crate) const fn can_prompt(&self) -> bool {
        self.options.can_prompt()
    }

    /// 获取交互提问器可变引用（非交互环境下调用其方法立即返回退出码 `2`）。
    pub(crate) fn prompter(&mut self) -> &mut dyn Prompter {
        self.prompter.as_mut()
    }

    /// 渲染结构化业务结果。
    ///
    /// 在 `Json`/`Ndjson` 模式下跳过 `build_table` 惰性闭包并执行 `--fields` 裁剪；
    /// 在 `Table`/`Md` 模式下渲染表格；若当前生效格式为 `Ics` 则立即返回退出码 `2`。
    ///
    /// # Errors
    ///
    /// - 当前输出格式为 [`OutputFormat::Ics`] 时返回退出码 `2`（`invalid_input`）。
    /// - 序列化失败、请求未知 `--fields` 字段或写入 `stdout` 失败时返回错误。
    pub(crate) fn render<T, F>(&mut self, value: &T, build_table: F) -> CliResult<()>
    where
        T: Serialize,
        F: FnOnce(&T) -> HumanView,
    {
        match self.options.format {
            OutputFormat::Ics => Err(CliError::invalid_input(
                "当前子命令不支持 iCalendar（ics）输出格式",
                "仅 zzu eas timetable 支持 --format ics；请改用 table、plain、json、ndjson 或 md。",
            )),
            OutputFormat::Json | OutputFormat::Ndjson => {
                let raw = serde_json::to_value(value).map_err(|error| {
                    CliError::new(
                        ErrorCode::Decode,
                        format!("序列化输出数据失败：{error}"),
                        "请稍后重试或升级客户端。",
                    )
                })?;
                let projected = if self.options.fields.is_empty() {
                    raw
                } else {
                    project_fields(&raw, &self.options.fields)?
                };
                let records = match (&projected, self.options.format) {
                    (Value::Array(items), OutputFormat::Ndjson) => items.as_slice(),
                    _ => std::slice::from_ref(&projected),
                };
                for record in records {
                    let line = serde_json::to_string(record).map_err(|error| {
                        CliError::new(
                            ErrorCode::Decode,
                            format!("编码 JSON 输出失败：{error}"),
                            "请稍后重试。",
                        )
                    })?;
                    self.write_stdout_line(&line)?;
                }
                Ok(())
            }
            OutputFormat::Plain => {
                let view = build_table(value);
                let mut lines = String::new();
                if view.shape == Shape::Detail {
                    let values = view.rows.iter().filter_map(|row| row.get(1));
                    append_tsv(&mut lines, values);
                } else {
                    for row in &view.rows {
                        append_tsv(&mut lines, row.iter());
                    }
                }
                self.write_raw(&lines)
            }
            OutputFormat::Table => {
                let spec = build_table(value);
                let rendered = render_terminal_table(&spec, self.options.is_stdout_tty);
                self.write_stdout_line(&rendered)
            }
            OutputFormat::Md => {
                let spec = build_table(value);
                let rendered = render_markdown_table(&spec);
                self.write_stdout_line(&rendered)
            }
        }
    }

    /// 直接向 `stdout` 写入纯文本载荷，供 `eas timetable -f ics` 使用。
    ///
    /// # Errors
    ///
    /// 写入标准输出失败时返回退出码为 `1` 的 [`CliError`]。
    pub(crate) fn write_raw(&mut self, content: &str) -> CliResult<()> {
        if let Some(filter) = &mut self.stdout_filter {
            let bytes: Vec<u8> = filter
                .strip_next(content.as_bytes())
                .flatten()
                .copied()
                .collect();
            return self.write_bytes(&bytes);
        }
        self.write_bytes(content.as_bytes())
    }

    pub(crate) fn redirect(&mut self, path: Option<&std::path::Path>) -> CliResult<()> {
        if let Some(file) = path.filter(|file| *file != std::path::Path::new("-")) {
            self.stdout =
                Box::new(std::fs::File::create(file).map_err(|error| local_io_error(&error))?);
            self.stdout_filter = Some(StripBytes::new());
            self.options.is_stdout_tty = false;
        }
        Ok(())
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> CliResult<()> {
        match self
            .stdout
            .write_all(bytes)
            .and_then(|()| self.stdout.flush())
        {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                self.stdout = Box::new(io::sink());
                Ok(())
            }
            Err(error) => Err(local_io_error(&error)),
        }
    }

    /// 向 `stderr` 输出状态提示（仅在 `stdout` 为终端且非 JSON/NDJSON 格式时输出）。
    pub(crate) fn notice(&mut self, message: &str) {
        if self.options.should_emit_json_error() {
            return;
        }
        let _ = writeln!(self.stderr, "{message}");
    }

    /// 将错误严格输出至 `stderr`（`stdout` 保持 0 字节输出）。
    ///
    /// 在非 TTY、JSON 或 NDJSON 模式下输出单行紧凑 [`crate::error::CliErrorEnvelope`]；
    /// 在交互终端模式下输出简洁中文错误消息、恢复指引与下一步命令。
    ///
    /// # Errors
    ///
    /// 写入 `stderr` 失败时返回 [`io::Error`]。
    pub(crate) fn write_error(&mut self, error: &CliError) -> io::Result<()> {
        if self.options.should_emit_json_error() {
            let line = serde_json::to_string(error.envelope()).map_err(io::Error::other)?;
            writeln!(self.stderr, "{line}")?;
            return self.stderr.flush();
        }

        let env = error.envelope();
        writeln!(
            self.stderr,
            "{} [{}] {}",
            "错误".red().bold(),
            env.code.yellow(),
            env.message
        )?;
        if !env.remediation.is_empty() {
            writeln!(self.stderr, "建议：{}", env.remediation)?;
        }
        if !env.next_commands.is_empty() {
            writeln!(self.stderr, "下一步：{}", env.next_commands.join("  |  "))?;
        }
        self.stderr.flush()
    }

    fn write_stdout_line(&mut self, line: &str) -> CliResult<()> {
        self.write_raw(&format!("{line}\n"))
    }
}

fn local_io_error(error: &io::Error) -> CliError {
    CliError::new(
        ErrorCode::LocalIo,
        format!("写入输出失败：{error}"),
        "请检查输出管道、文件权限和磁盘空间。",
    )
}

/// 按点路径列表执行严格 JSON 字段裁剪，并在遇到未知顶层或嵌套字段时返回退出码 `2`。
///
/// # Errors
///
/// - 字段路径为空或含空段时返回退出码 `2`（`invalid_input`）。
/// - 请求字段在目标非空 JSON 对象中不存在时返回退出码 `2`（`unknown_field`），并列出合法字段名。
pub(crate) fn project_fields(value: &Value, fields: &[String]) -> CliResult<Value> {
    if fields.is_empty() {
        return Ok(value.clone());
    }
    let tree = FieldTree::parse(fields)?;
    project_value(value, &tree)
}

#[derive(Default)]
struct FieldTree {
    children: BTreeMap<String, Self>,
}

pub(crate) fn field_path(raw: &str) -> CliResult<Vec<&str>> {
    let segments: Vec<_> = raw.split('.').map(str::trim).collect();
    if segments.contains(&"") {
        return Err(CliError::invalid_input(
            "字段路径包含空段",
            "请使用逗号分隔的点路径。",
        ));
    }
    Ok(segments)
}

impl FieldTree {
    fn parse(paths: &[String]) -> CliResult<Self> {
        let mut root = Self::default();
        for raw_path in paths {
            root.insert(&field_path(raw_path)?);
        }
        Ok(root)
    }

    fn insert(&mut self, segments: &[&str]) {
        let Some((head, tail)) = segments.split_first() else {
            return;
        };
        let entry = self.children.entry((*head).to_owned()).or_default();
        if !tail.is_empty() {
            entry.insert(tail);
        }
    }

    fn is_leaf(&self) -> bool {
        self.children.is_empty()
    }
}

fn project_value(value: &Value, tree: &FieldTree) -> CliResult<Value> {
    if tree.is_leaf() {
        return Ok(value.clone());
    }
    match value {
        Value::Array(items) => {
            let mut projected_items = Vec::with_capacity(items.len());
            for item in items {
                projected_items.push(project_value(item, tree)?);
            }
            Ok(Value::Array(projected_items))
        }
        Value::Object(map) => {
            let mut out = Map::new();
            let valid_keys: BTreeSet<&str> = map.keys().map(String::as_str).collect();
            for (field_name, sub_tree) in &tree.children {
                let Some(child_value) = map.get(field_name) else {
                    let available = valid_keys.iter().copied().collect::<Vec<_>>().join(", ");
                    return Err(CliError::unknown_field(
                        format!("字段 \"{field_name}\" 不存在；可用字段：{available}"),
                        "请核对 camelCase 字段名，或执行 zzu schema 查看完整输出结构。",
                    )
                    .with_next_commands(["zzu schema"]));
                };
                out.insert(field_name.clone(), project_value(child_value, sub_tree)?);
            }
            Ok(Value::Object(out))
        }
        Value::Null => Ok(Value::Null),
        _ => Err(CliError::unknown_field(
            "标量没有子字段",
            "请检查 --fields 路径。",
        )),
    }
}

fn non_empty_text(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|value| !value.is_empty())
}

fn append_tsv<'a>(lines: &mut String, cells: impl Iterator<Item = &'a String>) {
    let mut cells = cells.peekable();
    if cells.peek().is_none() {
        return;
    }
    for (index, cell) in cells.enumerate() {
        if index > 0 {
            lines.push('\t');
        }
        lines.push_str(&console::strip_ansi_codes(cell).replace(['\n', '\r', '\t'], " "));
    }
    lines.push('\n');
}

fn terminal_width(is_tty: bool) -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|raw| raw.parse::<u16>().ok())
        .filter(|width| *width > 0)
        .or_else(|| {
            is_tty
                .then(terminal_size::terminal_size)
                .flatten()
                .map(|size| size.0.0)
        })
        .map_or(120, usize::from)
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut used = 0;
    for cluster in console::strip_ansi_codes(text).graphemes(true) {
        let size = cluster.width();
        if cluster.contains('\n') || (used > 0 && used + size > width) {
            lines.push(String::new());
            used = 0;
        }
        if !cluster.contains('\n') {
            lines.last_mut().unwrap().push_str(cluster);
            used += size;
        }
    }
    lines
}

fn column_widths(view: &HumanView, width: usize) -> Vec<usize> {
    let mut ideal = vec![0; view.headers.len()];
    for row in std::iter::once(&view.headers).chain(&view.rows) {
        for (limit, cell) in ideal.iter_mut().zip(row) {
            for line in console::strip_ansi_codes(cell).lines() {
                *limit = (*limit).max(line.width());
            }
        }
    }
    let budget = width.saturating_sub(ideal.len().saturating_sub(1) * 2);
    let minimum = (budget / ideal.len().max(1)).clamp(2, 5);
    let mut widths = ideal
        .iter()
        .map(|&size| size.min(minimum))
        .collect::<Vec<_>>();
    let mut remaining = budget.saturating_sub(widths.iter().sum());
    for &index in &view.preferred_columns {
        let extra = ideal[index] - widths[index];
        if extra <= remaining {
            widths[index] += extra;
            remaining -= extra;
        }
    }
    while remaining > 0 {
        let Some(index) = (0..ideal.len())
            .filter(|&i| widths[i] < ideal[i])
            .min_by_key(|&i| widths[i])
        else {
            break;
        };
        widths[index] += 1;
        remaining -= 1;
    }
    widths
}

fn render_terminal_table(view: &HumanView, is_tty: bool) -> String {
    render_terminal_table_with_width(view, terminal_width(is_tty))
}

fn render_terminal_table_with_width(view: &HumanView, width: usize) -> String {
    if let Some(text) = view.message() {
        return text;
    }
    let widths = column_widths(view, width);
    let mut lines = Vec::new();
    if let Some(title) = &view.title {
        lines.extend(wrap(title, width));
    }
    let header = (view.shape == Shape::List).then_some(&view.headers);
    for row in header.into_iter().chain(&view.rows) {
        let cells = row
            .iter()
            .zip(&widths)
            .map(|(cell, &size)| wrap(cell, size))
            .collect::<Vec<_>>();
        let height = cells.iter().map(Vec::len).max().unwrap_or(0);
        for index in 0..height {
            let mut line = String::new();
            for (column, (cell, &size)) in cells.iter().zip(&widths).enumerate() {
                if column > 0 {
                    line.push_str("  ");
                }
                let value = cell.get(index).map_or("", String::as_str);
                let padding = " ".repeat(size.saturating_sub(value.width()));
                let right = view.right_columns.contains(&column);
                if right {
                    line.push_str(&padding);
                }
                line.push_str(value);
                if !right {
                    line.push_str(&padding);
                }
            }
            lines.push(line.trim_end().to_owned());
        }
    }
    if let Some(footer) = &view.footer {
        lines.extend(wrap(footer, width));
    }
    lines.join("\n")
}

fn render_markdown_table(spec: &HumanView) -> String {
    if let Some(text) = spec.message() {
        return text;
    }
    if spec.headers.is_empty() {
        return spec.empty_message.clone().unwrap_or_default();
    }

    let mut sections = Vec::with_capacity(3);
    if let Some(title) = non_empty_text(spec.title.as_deref()) {
        sections.push(format!("**{title}**"));
    }

    let mut lines = Vec::with_capacity(spec.rows.len() + 2);
    lines.push(format_md_row(&spec.headers));
    let separators = (0..spec.headers.len())
        .map(|index| {
            if spec.right_columns.contains(&index) {
                "---:"
            } else {
                "---"
            }
            .to_owned()
        })
        .collect::<Vec<_>>();
    lines.push(format_md_row(&separators));
    for row in &spec.rows {
        lines.push(format_md_row(row));
    }
    sections.push(lines.join("\n"));

    if let Some(footer) = non_empty_text(spec.footer.as_deref()) {
        sections.push(format!("> {footer}"));
    }
    sections.join("\n\n")
}

fn format_md_row(cells: &[String]) -> String {
    let escaped: Vec<String> = cells
        .iter()
        .map(|cell| {
            cell.replace('|', "\\|")
                .replace('\r', "")
                .replace('\n', "<br>")
        })
        .collect();
    format!("| {} |", escaped.join(" | "))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use secrecy::ExposeSecret;
    use serde_json::json;

    use super::*;

    fn make_engine_with_stdin(
        format: OutputFormat,
        fields: Vec<String>,
        is_tty: bool,
        prompter: Box<dyn Prompter>,
        stdin_bytes: Vec<u8>,
    ) -> (OutputEngine<'static>, SharedBuffer, SharedBuffer) {
        let options = OutputOptions {
            format,
            fields,
            is_stdout_tty: is_tty,
            is_stderr_tty: is_tty,
            is_stdin_tty: is_tty,
            is_no_input: !is_tty,
            is_no_color: !is_tty,
            is_ci: false,
        };
        make_engine_with_options(options, prompter, stdin_bytes)
    }

    fn make_engine_with_options(
        options: OutputOptions,
        prompter: Box<dyn Prompter>,
        stdin_bytes: Vec<u8>,
    ) -> (OutputEngine<'static>, SharedBuffer, SharedBuffer) {
        let stdout = SharedBuffer::new();
        let stderr = SharedBuffer::new();
        let engine = OutputEngine::with_io(
            options,
            OutputIo {
                stdin: Box::new(Cursor::new(stdin_bytes)),
                stdout: Box::new(stdout.clone()),
                stderr: Box::new(stderr.clone()),
                prompter,
            },
        );
        (engine, stdout, stderr)
    }

    fn make_engine(
        format: OutputFormat,
        fields: Vec<String>,
        is_tty: bool,
        prompter: Box<dyn Prompter>,
    ) -> (OutputEngine<'static>, SharedBuffer, SharedBuffer) {
        make_engine_with_stdin(format, fields, is_tty, prompter, Vec::new())
    }

    #[test]
    fn human_errors_follow_stderr_color_policy_and_leave_stdout_empty() {
        for (is_stderr_tty, is_no_color, should_color) in [
            (true, false, true),
            (false, false, false),
            (true, true, false),
        ] {
            let options = OutputOptions {
                format: OutputFormat::Table,
                fields: Vec::new(),
                is_stdout_tty: true,
                is_stderr_tty,
                is_stdin_tty: false,
                is_no_input: true,
                is_no_color,
                is_ci: false,
            };
            let (mut engine, stdout, stderr) =
                make_engine_with_options(options, Box::new(NonInteractivePrompter), Vec::new());
            engine
                .write_error(&CliError::invalid_input("参数无效", "请重试"))
                .expect("write error");
            assert_eq!(stdout.bytes(), [] as [u8; 0]);
            let diagnostic = stderr.text();
            if should_color {
                assert!(diagnostic.contains("\x1b["));
                assert!(diagnostic.contains("invalid_input"));
            } else {
                assert_eq!(diagnostic, "错误 [invalid_input] 参数无效\n建议：请重试\n");
            }
        }
    }

    #[test]
    fn redirected_stdout_strips_escape_sequences_split_across_writes() {
        let (mut engine, stdout, stderr) = make_engine(
            OutputFormat::Table,
            Vec::new(),
            false,
            Box::new(NonInteractivePrompter),
        );
        engine.write_raw("前\x1b[3").expect("write prefix");
        engine.write_raw("1m中\x1b[0m后").expect("write suffix");
        assert_eq!(stdout.text(), "前中后");
        assert_eq!(stderr.bytes(), [] as [u8; 0]);
    }

    #[test]
    fn non_tty_resolves_json_and_errors_keep_stdout_empty() {
        assert_eq!(
            OutputOptions::resolve_format(None, false),
            OutputFormat::Json
        );
        assert_eq!(
            OutputOptions::resolve_format(None, true),
            OutputFormat::Table
        );

        let (mut engine, stdout, stderr) = make_engine(
            OutputFormat::Json,
            Vec::new(),
            false,
            Box::new(NonInteractivePrompter),
        );
        assert!(!engine.can_prompt());

        let err = CliError::not_authenticated("尚未登录");
        engine.write_error(&err).expect("write error to stderr");

        assert!(
            stdout.bytes().is_empty(),
            "stdout must stay 0 bytes on error"
        );
        let parsed: crate::error::CliErrorEnvelope =
            serde_json::from_str(stderr.text().trim()).expect("stderr must contain valid envelope");
        assert_eq!(parsed.code, ErrorCode::NotAuthenticated);
        assert_eq!(parsed.exit_code, 3);
    }

    #[test]
    fn fields_projection_supports_nested_arrays_nulls_and_rejects_invalid_or_unknown_paths() {
        let sample = json!({
            "totalItems": 2,
            "nextCursor": null,
            "items": [
                {"subject": "教务通知", "from": "a@zzu.edu.cn", "size": 100},
                {"subject": "电费提醒", "from": "b@zzu.edu.cn", "size": 200}
            ]
        });

        let projected = project_fields(
            &sample,
            &[
                "items.subject".to_owned(),
                "items.from".to_owned(),
                "nextCursor.nested".to_owned(),
                "totalItems".to_owned(),
            ],
        )
        .expect("valid nested projection");
        assert_eq!(
            projected,
            json!({
                "totalItems": 2,
                "nextCursor": null,
                "items": [
                    {"subject": "教务通知", "from": "a@zzu.edu.cn"},
                    {"subject": "电费提醒", "from": "b@zzu.edu.cn"}
                ]
            })
        );

        for empty_segment in ["", ".items", "items.", "items..subject"] {
            let err = project_fields(&sample, &[empty_segment.to_owned()])
                .expect_err("empty segment must fail");
            assert_eq!(err.code(), ErrorCode::InvalidInput, "{empty_segment}");
        }

        let scalar_err = project_fields(&sample, &["totalItems.sub".to_owned()])
            .expect_err("scalar subfield must fail");
        assert_eq!(scalar_err.code(), ErrorCode::UnknownField);

        let err = project_fields(&sample, &["nonExistentField".to_owned()])
            .expect_err("unknown field must fail");
        assert_eq!(err.code(), ErrorCode::UnknownField);
        assert_eq!(err.exit_code(), crate::error::EXIT_INVALID_INPUT);
        assert!(err.message().contains("totalItems"));
    }

    #[test]
    fn render_skips_table_builder_in_json_and_formats_markdown_and_ndjson() {
        let payload = vec![
            json!({"id": "1", "name": "A|B"}),
            json!({"id": "2", "name": "C"}),
        ];

        let (mut json_engine, stdout, _) = make_engine(
            OutputFormat::Json,
            vec!["id".to_owned()],
            false,
            Box::new(NonInteractivePrompter),
        );
        json_engine
            .render(&payload, |_| {
                panic!("build_table must be skipped in JSON mode")
            })
            .expect("render json");
        assert_eq!(stdout.text().trim(), r#"[{"id":"1"},{"id":"2"}]"#);

        let (mut ndjson_engine, nd_stdout, _) = make_engine(
            OutputFormat::Ndjson,
            vec!["id".to_owned()],
            false,
            Box::new(NonInteractivePrompter),
        );
        ndjson_engine
            .render(&payload, |_| {
                panic!("build_table must be skipped in NDJSON mode")
            })
            .expect("render ndjson");
        let nd_text = nd_stdout.text();
        let lines: Vec<&str> = nd_text.lines().collect();
        assert_eq!(lines, vec![r#"{"id":"1"}"#, r#"{"id":"2"}"#]);

        let (mut md_engine, md_stdout, _) = make_engine(
            OutputFormat::Md,
            Vec::new(),
            false,
            Box::new(NonInteractivePrompter),
        );
        md_engine
            .render(&payload, |_| {
                HumanView::new(["ID", "名称"])
                    .with_row(["1", "A|B"])
                    .with_row(["2", "C"])
            })
            .expect("render markdown");
        assert!(md_stdout.text().contains("| 1 | A\\|B |"));

        let (mut ics_engine, _, _) = make_engine(
            OutputFormat::Ics,
            Vec::new(),
            false,
            Box::new(NonInteractivePrompter),
        );
        let ics_err = ics_engine
            .render(&payload, |_| HumanView::default())
            .expect_err("ics must be rejected by render()");
        assert_eq!(ics_err.exit_code(), crate::error::EXIT_INVALID_INPUT);
    }

    #[test]
    fn non_interactive_prompter_fails_fast_with_exit_code_2() {
        let mut prompter = NonInteractivePrompter;
        assert_eq!(
            prompter
                .input("学号", None)
                .expect_err("no input")
                .exit_code(),
            2
        );
        assert_eq!(
            prompter
                .password("密码")
                .expect_err("no password")
                .exit_code(),
            2
        );
        assert_eq!(
            prompter
                .confirm("确认扣款？", false)
                .expect_err("no confirm")
                .exit_code(),
            2
        );
    }

    #[test]
    fn terminal_stdin_rejects_explicit_pipe_modes() {
        let (mut engine, _, _) = make_engine_with_stdin(
            OutputFormat::Json,
            vec![],
            true,
            Box::new(NonInteractivePrompter),
            b"example".to_vec(),
        );
        assert_eq!(engine.read_stdin_secret("密码").unwrap_err().exit_code(), 2);
        assert_eq!(engine.read_stdin_string("JSON").unwrap_err().exit_code(), 2);
    }

    #[test]
    fn injected_stdin_reads_secrets_and_json_payloads_without_blocking() {
        let (mut secret_engine, _, _) = make_engine_with_stdin(
            OutputFormat::Json,
            Vec::new(),
            false,
            Box::new(NonInteractivePrompter),
            b"  pw with spaces  \r\n".to_vec(),
        );
        let secret = secret_engine
            .read_stdin_secret("CAS 密码")
            .expect("read stdin secret");
        assert_eq!(secret.expose_secret(), "  pw with spaces  ");

        let (mut json_engine, _, _) = make_engine_with_stdin(
            OutputFormat::Json,
            Vec::new(),
            false,
            Box::new(NonInteractivePrompter),
            br#"{"campusId":1,"date":"2026-11-27"}"#.to_vec(),
        );
        let text = json_engine
            .read_stdin_string("查询 JSON")
            .expect("read stdin string");
        assert_eq!(text, r#"{"campusId":1,"date":"2026-11-27"}"#);

        let (mut empty_engine, _, _) = make_engine_with_stdin(
            OutputFormat::Json,
            Vec::new(),
            false,
            Box::new(NonInteractivePrompter),
            b"   \n".to_vec(),
        );
        let err = empty_engine
            .read_stdin_string("查询 JSON")
            .expect_err("blank stdin must fail");
        assert_eq!(err.exit_code(), crate::error::EXIT_INVALID_INPUT);
    }

    #[test]
    fn table_title_and_footer_render_in_table_and_md_and_empty_shows_only_hint() {
        let non_empty = HumanView::new(["项目", "数值"])
            .with_title("2026-11-27（周五 · 第 12 周）")
            .with_footer("共 1 项")
            .with_empty_message("暂无记录。")
            .with_row(["状态", "正常"]);

        let rendered_table = render_terminal_table_with_width(&non_empty, 80);
        let lines: Vec<&str> = rendered_table.lines().collect();
        assert_eq!(
            lines.first().copied(),
            Some("2026-11-27（周五 · 第 12 周）")
        );
        assert_eq!(lines.last().copied(), Some("共 1 项"));

        let rendered_md = render_markdown_table(&non_empty);
        assert!(rendered_md.starts_with("**2026-11-27（周五 · 第 12 周）**\n\n| 项目 | 数值 |"));
        assert!(rendered_md.ends_with("\n\n> 共 1 项"));

        let empty = HumanView::new(["项目", "数值"])
            .with_title("不应显示的标题")
            .with_footer("不应显示的脚注")
            .with_empty_message("今日无排课。");
        assert_eq!(render_terminal_table_with_width(&empty, 80), "今日无排课。");
        assert_eq!(render_markdown_table(&empty), "今日无排课。");
    }

    #[test]
    fn narrow_lists_release_preferred_columns_and_align_numbers() {
        let view = HumanView::new(["日期", "教师", "课程", "学分"])
            .with_preferred_columns([0, 1])
            .align_right([3])
            .with_row(["2026-12-15", &"王老师".repeat(40), "程序设计", "3"]);
        for width in [60, 80] {
            let text = render_terminal_table_with_width(&view, width);
            assert!(text.lines().all(|line| line.width() <= width));
            assert!(text.contains("2026-12-15"));
            assert!(!text.contains('│'));
        }
        assert!(render_markdown_table(&view).contains("---:"));
    }

    #[test]
    fn plain_has_one_physical_line_per_record() {
        let (mut engine, stdout, _) = make_engine(
            OutputFormat::Plain,
            vec![],
            false,
            Box::new(NonInteractivePrompter),
        );
        engine
            .render(&(), |()| HumanView::new(["列"]).with_empty_message("无"))
            .unwrap();
        assert_eq!(stdout.text(), "");
        engine
            .render(&(), |()| {
                HumanView::new(["甲", "乙"])
                    .with_row(["a\nb", "\x1b[31m红\t色"])
                    .with_footer("总计")
            })
            .unwrap();
        assert_eq!(stdout.text(), "a b\t红 色\n");

        stdout.clear();
        engine
            .render(&(), |()| {
                HumanView::detail()
                    .with_row(["账号", "202400000001"])
                    .with_row(["状态", "有效"])
            })
            .unwrap();
        assert_eq!(stdout.text(), "202400000001\t有效\n");
    }

    #[test]
    fn format_zoned_converts_to_shanghai_for_minutes_and_seconds() {
        let utc_time: ZonedDateTime = "2026-11-27T06:08:09+00:00[UTC]".parse().expect("utc zoned");
        assert_eq!(format_zoned_min(&utc_time), "2026-11-27 14:08");
        assert_eq!(format_zoned_sec(&utc_time), "2026-11-27 14:08:09");

        let tokyo_time: ZonedDateTime = "2026-11-27T17:30:45+09:00[Asia/Tokyo]"
            .parse()
            .expect("tokyo zoned");
        assert_eq!(format_zoned_min(&tokyo_time), "2026-11-27 16:30");
        assert_eq!(format_zoned_sec(&tokyo_time), "2026-11-27 16:30:45");
    }

    #[test]
    fn web_url_stays_intact_in_narrow_tables_and_markdown() {
        let output = WebUrlOutput {
            target: "library".to_owned(),
            url: format!(
                "https://example.org/login?ticket={}&next=%2Fhome",
                "a".repeat(160)
            ),
        };
        let spec = build_web_url_table(&output);
        for rendered in [
            render_terminal_table_with_width(&spec, 40),
            render_markdown_table(&spec),
        ] {
            assert!(rendered.contains(&output.target));
            assert_eq!(rendered.lines().last(), Some(output.url.as_str()));
        }
    }
}
