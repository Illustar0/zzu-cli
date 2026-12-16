//! 郑州大学校园服务命令行工具。

#![forbid(unsafe_code)]

mod cli;
mod cmd;
mod completions;
mod config;
mod error;
mod output;
mod session;
mod vault;

use std::{
    ffi::OsString,
    io::{self, IsTerminal},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

use clap::{CommandFactory, FromArgMatches, error::ErrorKind};
#[cfg(test)]
use {
    output::{NonInteractivePrompter, OutputIo},
    std::io::Write,
};

use crate::{
    cli::{Cli, OutputFormat},
    config::{AppPaths, EnvSnapshot, load_file_config, merge_config},
    error::{CliError, EXIT_OK},
    output::{OutputEngine, OutputOptions},
    session::{AppContext, NativeZzuBackend},
    vault::VaultStore,
};

fn main() -> ExitCode {
    completions::complete_from_env();
    run_process()
}

/// 启动期解析错误上下文，封装参数与终端探测状态以满足函数 1～3 显式参数约束。
#[derive(Clone, Debug)]
struct ClapErrorContext<'a> {
    /// 原始命令行参数切片。
    raw_args: &'a [OsString],
    /// 当前环境变量快照。
    env_snapshot: &'a EnvSnapshot,
    /// `stdout` 是否连接交互终端。
    is_stdout_tty: bool,
    /// `stderr` 是否连接交互终端。
    is_stderr_tty: bool,
}

/// 启动期解析错误输出流封装。
#[cfg(test)]
struct ClapErrorStreams<'a> {
    /// 标准输出目标（仅 `--help` 与 `--version` 写入）。
    stdout: &'a mut dyn Write,
    /// 标准错误目标（解析失败时写入错误信封或中文错误）。
    stderr: &'a mut dyn Write,
}

/// Clap 传播全局参数时会覆盖外层值。让各层独立解析累积选项，再按路径合并。
fn parse_invocation(args: &[OsString]) -> clap::error::Result<(Cli, String)> {
    fn attach(command: clap::Command, options: &[clap::Arg]) -> clap::Command {
        command
            .args(options.iter().cloned())
            .mut_subcommands(|child| attach(child, options))
    }
    let root = Cli::command()
        .mut_arg("format", |arg| arg.global(false))
        .mut_arg("fields", |arg| arg.global(false));
    let options: Vec<_> = root
        .get_arguments()
        .filter(|arg| matches!(arg.get_id().as_str(), "format" | "fields"))
        .cloned()
        .collect();
    let matches = cli::build_command(root.mut_subcommands(|child| attach(child, &options)))
        .try_get_matches_from(args)?;
    let mut cli = Cli::from_arg_matches(&matches)?;
    if matches.value_source("account") != Some(clap::parser::ValueSource::CommandLine) {
        cli.global.account = None;
    }
    let mut path = Vec::new();
    let mut current = &matches;
    while let Some((name, child)) = current.subcommand() {
        path.push(name);
        cli.global.format.extend(
            child
                .get_many::<OutputFormat>("format")
                .into_iter()
                .flatten()
                .copied(),
        );
        cli.global.fields.extend(
            child
                .get_many::<String>("fields")
                .into_iter()
                .flatten()
                .cloned(),
        );
        current = child;
    }
    Ok((cli, path.join(" ")))
}

/// 真实进程入口：读取命令行参数并执行命令，返回确定性 [`ExitCode`]。
#[tokio::main]
async fn run_process() -> ExitCode {
    let raw_args: Vec<OsString> = std::env::args_os().collect();
    ExitCode::from(run_from_args(&raw_args).await)
}

async fn run_from_args(raw_args: &[OsString]) -> u8 {
    let env_snapshot = EnvSnapshot::from_process();
    let is_stdout_tty = io::stdout().is_terminal();
    let is_stderr_tty = io::stderr().is_terminal();

    let (cli, path) = match parse_invocation(raw_args) {
        Ok(parsed) => parsed,
        Err(clap_error) => {
            let context = ClapErrorContext {
                raw_args,
                env_snapshot: &env_snapshot,
                is_stdout_tty,
                is_stderr_tty,
            };
            return emit_clap_error(&clap_error, &context, OutputEngine::from_stdio_options);
        }
    };

    let bootstrap = || {
        let paths = AppPaths::resolve_with_env(cli.global.config_dir.as_deref(), &env_snapshot)?;
        let file = load_file_config(&paths.config_file())?;
        let config = merge_config(&cli.global, &env_snapshot, &file)?;
        Ok::<_, CliError>((paths, config))
    };
    let (paths, app_config) = match bootstrap() {
        Ok(result) => result,
        Err(error) => {
            let format = config::resolve_format(&cli.global, &env_snapshot).unwrap_or_else(|_| {
                cli.global
                    .is_json
                    .then_some(OutputFormat::Json)
                    .or_else(|| cli.global.format.first().copied())
            });
            let options = OutputOptions {
                format: OutputOptions::resolve_format(format, is_stdout_tty),
                fields: Vec::new(),
                is_stdout_tty,
                is_stderr_tty,
                is_stdin_tty: false,
                is_no_input: true,
                is_no_color: cli.global.is_no_color || env_snapshot.is_color_disabled(),
                is_ci: env_snapshot.is_ci(),
            };
            let _ = OutputEngine::from_stdio_options(options).write_error(&error);
            return error.exit_code();
        }
    };
    let timeout = Duration::from_millis(app_config.timeout_ms.get());
    let vault = VaultStore::new(paths.clone());
    let output = OutputEngine::for_stdio(&app_config, cli.global.fields.clone());
    let mut ctx = AppContext {
        global: &cli.global,
        config: app_config,
        env: env_snapshot,
        paths,
        vault,
        backend: Box::new(NativeZzuBackend::new(timeout)),
        output,
        now_epoch_override: None,
    };

    match cmd::dispatch(&path, &cli.command, &mut ctx).await {
        Ok(()) => EXIT_OK,
        Err(error) => {
            let _ = ctx.output.write_error(&error);
            error.exit_code()
        }
    }
}

/// 捕获并处理 `clap` 解析错误：
/// - `--help` / `--version` 正常写入 `stdout` 并返回退出码 `0`；
/// - 其余解析错误在非 TTY 或 JSON 模式下以退出码 `2` 向 `stderr` 输出 [`crate::error::CliErrorEnvelope`]，确保 `stdout` 为 0 字节。
#[must_use]
#[cfg(test)]
fn handle_clap_error(
    clap_error: &clap::Error,
    context: &ClapErrorContext<'_>,
    streams: ClapErrorStreams<'_>,
) -> u8 {
    emit_clap_error(clap_error, context, |options| {
        OutputEngine::with_io(
            options,
            OutputIo {
                stdin: Box::new(io::empty()),
                stdout: Box::new(streams.stdout),
                stderr: Box::new(streams.stderr),
                prompter: Box::new(NonInteractivePrompter),
            },
        )
    })
}

fn emit_clap_error<'a>(
    clap_error: &clap::Error,
    context: &ClapErrorContext<'_>,
    make_engine: impl FnOnce(OutputOptions) -> OutputEngine<'a>,
) -> u8 {
    let is_display = matches!(
        clap_error.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
    );
    let configured_format = if is_display {
        None
    } else {
        detect_preferred_format(context.raw_args, context.env_snapshot)
    };
    let is_no_color = context.env_snapshot.is_color_disabled()
        || context
            .raw_args
            .iter()
            .skip(1)
            .take_while(|arg| *arg != "--")
            .any(|arg| arg == "--no-color");
    let mut engine = make_engine(OutputOptions {
        format: OutputOptions::resolve_format(configured_format, context.is_stdout_tty),
        fields: Vec::new(),
        is_stdout_tty: context.is_stdout_tty,
        is_stderr_tty: context.is_stderr_tty,
        is_stdin_tty: false,
        is_no_input: true,
        is_no_color,
        is_ci: context.env_snapshot.is_ci(),
    });
    let should_guide = matches!(
        clap_error.kind(),
        ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand | ErrorKind::MissingSubcommand
    ) && context.is_stdout_tty
        && !matches!(
            configured_format,
            Some(OutputFormat::Json | OutputFormat::Ndjson)
        );
    if is_display || should_guide {
        let text = if should_guide {
            let path = completions::diagnostic_command(context.raw_args);
            let mut root = cli::build_command(Cli::command());
            let mut group = &mut root;
            for name in path.split_whitespace().skip(1) {
                group = group
                    .find_subcommand_mut(name)
                    .expect("canonical command path");
            }
            group.render_help()
        } else {
            clap_error.render()
        };
        if let Err(error) = engine.write_raw(&text.ansi().to_string()) {
            let _ = engine.write_error(&error);
            return error.exit_code();
        }
        return EXIT_OK;
    }

    let cli_error = CliError::from_clap(
        clap_error,
        &completions::diagnostic_command(context.raw_args),
    );
    let _ = engine.write_error(&cli_error);
    cli_error.exit_code()
}

fn detect_preferred_format(
    raw_args: &[OsString],
    env_snapshot: &EnvSnapshot,
) -> Option<OutputFormat> {
    if let Some(from_args) = format_hints(raw_args).next() {
        return Some(from_args);
    }
    if raw_args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--fields" || arg.to_string_lossy().starts_with("--fields="))
    {
        return Some(OutputFormat::Json);
    }
    if let Some(raw_env) = env_snapshot.format.as_deref()
        && let Some(parsed) = parse_format_hint(raw_env)
    {
        return Some(parsed);
    }
    let cli_config_dir = extract_config_dir_from_args(raw_args);
    let paths = AppPaths::resolve_with_env(cli_config_dir.as_deref(), env_snapshot).ok()?;
    load_file_config(&paths.config_file()).ok()?.format
}

fn format_hints(raw_args: &[OsString]) -> impl Iterator<Item = OutputFormat> + '_ {
    let mut args = raw_args.iter().skip(1).take_while(|arg| *arg != "--");
    std::iter::from_fn(move || {
        while let Some(arg) = args.next() {
            let Some(text) = arg.to_str() else {
                continue;
            };
            let raw = match text {
                "--plain" => return Some(OutputFormat::Plain),
                "--json" => return Some(OutputFormat::Json),
                "--format" | "-f" => args.next().and_then(|arg| arg.to_str()),
                _ => text.strip_prefix("--format=").or_else(|| {
                    text.strip_prefix("-f")
                        .map(|value| value.trim_start_matches('='))
                }),
            };
            if let Some(format) = raw.and_then(parse_format_hint) {
                return Some(format);
            }
        }
        None
    })
}

fn extract_config_dir_from_args(raw_args: &[OsString]) -> Option<PathBuf> {
    let mut iter = raw_args.iter().peekable();
    while let Some(arg) = iter.next() {
        let Some(text) = arg.to_str() else {
            continue;
        };
        if let Some(val) = text.strip_prefix("--config-dir=")
            && !val.is_empty()
        {
            return Some(PathBuf::from(val));
        }
        if text == "--config-dir"
            && let Some(next) = iter.peek()
            && !next.is_empty()
        {
            return Some(PathBuf::from(next));
        }
    }
    None
}

fn parse_format_hint(raw: &str) -> Option<OutputFormat> {
    config::parse_output_format(raw).ok()
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use tempfile::TempDir;

    use super::*;
    use crate::error::{CliErrorEnvelope, EXIT_INVALID_INPUT, ErrorCode};

    #[test]
    fn startup_format_respects_explicit_flags_before_file_loading() {
        for (args, env_format, expected) in [
            ("zzu schema --fields command", "table", OutputFormat::Json),
            ("zzu --plain schema", "json", OutputFormat::Plain),
            (
                "zzu schema --fields command -fndjson",
                "plain",
                OutputFormat::Ndjson,
            ),
        ] {
            let args: Vec<_> = args.split_whitespace().map(OsString::from).collect();
            let (cli, _) = parse_invocation(&args).unwrap();
            let env = EnvSnapshot {
                format: Some(env_format.to_owned()),
                ..Default::default()
            };
            let selected = config::resolve_format(&cli.global, &env).unwrap();
            assert_eq!(OutputOptions::resolve_format(selected, true), expected);
        }
    }

    #[test]
    fn clap_help_respects_stdout_tty_snapshot_and_raw_flags() {
        let no_color = EnvSnapshot {
            no_color: Some("1".into()),
            ..EnvSnapshot::default()
        };
        let dumb = EnvSnapshot {
            term: Some("dumb".into()),
            ..EnvSnapshot::default()
        };
        for (is_stdout_tty, env_snapshot, has_flag, should_color) in [
            (true, EnvSnapshot::default(), false, true),
            (false, EnvSnapshot::default(), false, false),
            (true, no_color, false, false),
            (true, dumb, false, false),
            (true, EnvSnapshot::default(), true, false),
        ] {
            let mut args: Vec<OsString> = vec!["zzu".into(), "--help".into()];
            if has_flag {
                args.push("--no-color".into());
            }
            let clap_err = parse_invocation(&args).expect_err("help triggers DisplayHelp");
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let code = handle_clap_error(
                &clap_err,
                &ClapErrorContext {
                    raw_args: &args,
                    env_snapshot: &env_snapshot,
                    is_stdout_tty,
                    is_stderr_tty: !is_stdout_tty,
                },
                ClapErrorStreams {
                    stdout: &mut stdout,
                    stderr: &mut stderr,
                },
            );
            assert_eq!(code, EXIT_OK);
            assert_eq!(stderr, [] as [u8; 0]);
            let help = String::from_utf8(stdout).expect("UTF-8 help");
            assert!(help.contains("--help"));
            assert!(help.contains("Display documentation for a command"));
            if should_color {
                assert!(help.contains("\x1b[1m\x1b[32mUsage:\x1b[0m"));
                assert!(help.contains("\x1b[1m\x1b[36mzzu\x1b[0m"));
                assert!(help.contains("\x1b[36m[OPTIONS]\x1b[0m"));
            } else {
                assert!(!help.contains('\x1b'));
                assert_eq!(help, clap_err.render().to_string());
            }
        }
    }

    #[test]
    fn bare_groups_guide_terminal_users() {
        let render_tty = |words: &[&str]| -> String {
            let args: Vec<OsString> = words.iter().map(OsString::from).collect();
            let error = parse_invocation(&args).unwrap_err();
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let status = handle_clap_error(
                &error,
                &ClapErrorContext {
                    raw_args: &args,
                    env_snapshot: &EnvSnapshot::default(),
                    is_stdout_tty: true,
                    is_stderr_tty: true,
                },
                ClapErrorStreams {
                    stdout: &mut stdout,
                    stderr: &mut stderr,
                },
            );
            assert_eq!(status, EXIT_OK, "{words:?}");
            assert_eq!(stderr, [] as [u8; 0], "{words:?}");
            String::from_utf8(stdout).unwrap()
        };

        for (path, expected_hint, help_args) in [
            (
                "zzu",
                "Use `zzu help` for more details.",
                &["zzu", "help"][..],
            ),
            (
                "zzu auth",
                "Use `zzu help auth` for more details.",
                &["zzu", "help", "auth"][..],
            ),
            (
                "zzu eas",
                "Use `zzu help eas` for more details.",
                &["zzu", "help", "eas"][..],
            ),
            (
                "zzu ecard",
                "Use `zzu help ecard` for more details.",
                &["zzu", "help", "ecard"][..],
            ),
            (
                "zzu ecard order",
                "Use `zzu help ecard order` for more details.",
                &["zzu", "help", "ecard", "order"][..],
            ),
            (
                "zzu mail",
                "Use `zzu help mail` for more details.",
                &["zzu", "help", "mail"][..],
            ),
            (
                "zzu net",
                "Use `zzu help net` for more details.",
                &["zzu", "help", "net"][..],
            ),
        ] {
            let bare_words: Vec<&str> = path.split_whitespace().chain(["--no-color"]).collect();
            let short_words: Vec<&str> = path
                .split_whitespace()
                .chain(["-h", "--no-color"])
                .collect();
            let long_flag_words: Vec<&str> = path
                .split_whitespace()
                .chain(["--help", "--no-color"])
                .collect();

            let bare = render_tty(&bare_words);
            assert_eq!(bare, render_tty(&short_words), "{path}");
            assert_eq!(bare, render_tty(&long_flag_words), "{path}");
            assert!(!bare.contains("\nOptions:\n"), "{path}");
            assert!(bare.contains("\nOutput options:\n"), "{path}");
            assert!(bare.contains("\nGlobal options:\n"), "{path}");
            assert!(bare.contains(expected_hint), "{path}");
            assert!(!bare.contains("Examples:"), "{path}");

            let mut detailed_words = vec!["zzu", "--no-color"];
            detailed_words.extend_from_slice(&help_args[1..]);
            let detailed = render_tty(&detailed_words);
            assert!(detailed.contains("Examples:"), "{path}");
            assert!(!detailed.contains(expected_hint), "{path}");
        }

        let timetable = render_tty(&["zzu", "eas", "timetable", "-h", "--no-color"]);
        let options_pos = timetable
            .find("\nOptions:\n")
            .expect("local Options section");
        let output_pos = timetable
            .find("\nOutput options:\n")
            .expect("Output options section");
        let global_pos = timetable
            .find("\nGlobal options:\n")
            .expect("Global options section");
        assert!(options_pos < output_pos && output_pos < global_pos);
    }

    #[test]
    fn clap_parse_error_in_non_tty_emits_json_envelope_on_stderr_with_empty_stdout() {
        let args: Vec<OsString> = vec![
            "zzu".into(),
            "auth".into(),
            "login".into(),
            "--password".into(),
            "123".into(),
        ];
        let clap_err = Cli::try_parse_from(&args).expect_err("plaintext password flag must fail");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = handle_clap_error(
            &clap_err,
            &ClapErrorContext {
                raw_args: &args,
                env_snapshot: &EnvSnapshot::default(),
                is_stdout_tty: false,
                is_stderr_tty: false,
            },
            ClapErrorStreams {
                stdout: &mut stdout,
                stderr: &mut stderr,
            },
        );
        assert_eq!(code, EXIT_INVALID_INPUT);
        assert!(stdout.is_empty(), "stdout must be 0 bytes on parse error");
        let envelope: CliErrorEnvelope =
            serde_json::from_slice(&stderr).expect("stderr must be valid CliErrorEnvelope JSON");
        assert_eq!(envelope.code, ErrorCode::InvalidInput);
        assert_eq!(envelope.exit_code, EXIT_INVALID_INPUT);
    }

    #[test]
    fn clap_parse_error_in_tty_honors_config_toml_json_output_preference() {
        let temp = TempDir::new().expect("temp dir");
        std::fs::write(temp.path().join("config.toml"), "format = \"json\"\n")
            .expect("write config.toml");

        let args: Vec<OsString> = vec![
            "zzu".into(),
            "--config-dir".into(),
            temp.path().as_os_str().to_owned(),
            "auth".into(),
            "login".into(),
            "--unknown-flag".into(),
        ];
        let clap_err = Cli::try_parse_from(&args).expect_err("unknown flag must fail");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = handle_clap_error(
            &clap_err,
            &ClapErrorContext {
                raw_args: &args,
                env_snapshot: &EnvSnapshot::default(),
                is_stdout_tty: true,
                is_stderr_tty: true,
            },
            ClapErrorStreams {
                stdout: &mut stdout,
                stderr: &mut stderr,
            },
        );
        assert_eq!(code, EXIT_INVALID_INPUT);
        assert_eq!(stdout, [] as [u8; 0]);
        let envelope: CliErrorEnvelope =
            serde_json::from_slice(&stderr).expect("TTY with config format=json must emit JSON");
        assert_eq!(envelope.code, ErrorCode::InvalidInput);
    }
}
