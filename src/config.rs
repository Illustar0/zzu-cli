//! 目录定位与四级配置合并（`Flags > Env > config.toml > Default`）。
//!
//! 本模块基于 [`etcetera::choose_base_strategy`] 遵循跨平台目录规范，并允许通过
//! `ZZU_CONFIG_DIR`、`ZZU_STATE_DIR` 与 `ZZU_CACHE_DIR` 覆盖本地目录路径，便于隔离测试与沙盒环境。

use std::{
    env, fs,
    num::NonZeroU64,
    path::{Path, PathBuf},
    str::FromStr,
};

use etcetera::BaseStrategy;
use serde::{Deserialize, Serialize};

use crate::{
    cli::{GlobalArgs, OutputFormat},
    error::{CliError, CliResult},
    vault::{atomic_write_private_file, lock_private_file},
};

/// 默认单次网络操作超时时限（毫秒）。
pub(crate) const DEFAULT_TIMEOUT_MS: u64 = 15_000;
/// 默认校园网自助服务根地址。
pub(crate) const DEFAULT_SELF_SERVICE_URL: &str = "http://10.2.7.16:8080/Self";

/// 持久化于 `config.toml` 的非敏感用户偏好设置。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileConfig {
    /// 默认操作的学号或工号。
    #[serde(default)]
    pub(crate) default_account: Option<String>,
    /// 默认输出格式偏好。
    #[serde(default)]
    pub(crate) format: Option<OutputFormat>,
    /// 默认单次网络操作超时时限（毫秒，默认 15000）。
    #[serde(default)]
    pub(crate) timeout_ms: Option<NonZeroU64>,
    /// 校园网附加配置。
    #[serde(default)]
    pub(crate) network: NetworkConfig,
}

/// 校园网自助服务地址配置。
///
/// 合并优先级：命令行显式标志 > 环境变量（`ZZU_SELF_SERVICE_URL`）> `config.toml` > 内置默认值。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NetworkConfig {
    /// 校园网自助服务根地址（默认 `"http://10.2.7.16:8080/Self"`）。
    #[serde(default)]
    pub(crate) self_service_url: Option<String>,
}

/// 环境变量快照，支持确定性单测注入而不修改进程全局环境。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct EnvSnapshot {
    /// 用户主目录与 XDG 基础目录快照。
    pub(crate) home: Option<PathBuf>,
    /// `XDG_CONFIG_HOME`
    pub(crate) xdg_config_home: Option<PathBuf>,
    /// `XDG_STATE_HOME`
    pub(crate) xdg_state_home: Option<PathBuf>,
    /// `XDG_CACHE_HOME`
    pub(crate) xdg_cache_home: Option<PathBuf>,
    /// `ZZU_ACCOUNT` 环境变量值。
    pub(crate) account: Option<String>,
    /// `ZZU_FORMAT` 环境变量值。
    pub(crate) format: Option<String>,
    /// `ZZU_NO_INPUT` 环境变量值。
    pub(crate) no_input: Option<String>,
    /// `ZZU_TIMEOUT_MS` 环境变量值。
    pub(crate) timeout_ms: Option<String>,
    /// `ZZU_CONFIG_DIR` 环境变量值。
    pub(crate) config_dir: Option<PathBuf>,
    /// `ZZU_STATE_DIR` 环境变量值。
    pub(crate) state_dir: Option<PathBuf>,
    /// `ZZU_CACHE_DIR` 环境变量值。
    pub(crate) cache_dir: Option<PathBuf>,
    /// `ZZU_SELF_SERVICE_URL` 环境变量值。
    pub(crate) self_service_url: Option<String>,
    /// `ZZU_PASSWORD_FILE` 环境变量值（CAS 密码文件路径）。
    pub(crate) password_file: Option<PathBuf>,
    /// `ZZU_NET_PASSWORD_FILE` 环境变量值（校园网密码文件路径）。
    pub(crate) net_password_file: Option<PathBuf>,
    /// `ZZU_PAYMENT_PASSWORD_FILE` 环境变量值（校园卡支付密码文件路径）。
    pub(crate) payment_password_file: Option<PathBuf>,
    /// `NO_COLOR` 环境变量值。
    pub(crate) no_color: Option<String>,
    /// `TERM` 环境变量值。
    pub(crate) term: Option<String>,
    /// `CI` 环境变量值。
    pub(crate) ci: Option<String>,
}

impl EnvSnapshot {
    /// 从当前进程环境变量采集快照。
    #[must_use]
    pub(crate) fn from_process() -> Self {
        #[cfg(unix)]
        let xdg = etcetera::base_strategy::Xdg::new().ok();
        Self {
            #[cfg(unix)]
            home: xdg.as_ref().map(|dirs| dirs.home_dir().to_owned()),
            #[cfg(not(unix))]
            home: env::home_dir(),
            xdg_config_home: env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
            xdg_state_home: env::var_os("XDG_STATE_HOME").map(PathBuf::from),
            xdg_cache_home: env::var_os("XDG_CACHE_HOME").map(PathBuf::from),
            account: non_empty_env("ZZU_ACCOUNT"),
            format: non_empty_env("ZZU_FORMAT"),
            no_input: non_empty_env("ZZU_NO_INPUT"),
            timeout_ms: non_empty_env("ZZU_TIMEOUT_MS"),
            config_dir: non_empty_env("ZZU_CONFIG_DIR").map(PathBuf::from),
            state_dir: non_empty_env("ZZU_STATE_DIR").map(PathBuf::from),
            cache_dir: non_empty_env("ZZU_CACHE_DIR").map(PathBuf::from),
            self_service_url: non_empty_env("ZZU_SELF_SERVICE_URL"),
            password_file: non_empty_env("ZZU_PASSWORD_FILE").map(PathBuf::from),
            net_password_file: non_empty_env("ZZU_NET_PASSWORD_FILE").map(PathBuf::from),
            payment_password_file: non_empty_env("ZZU_PAYMENT_PASSWORD_FILE").map(PathBuf::from),
            no_color: env::var_os("NO_COLOR").map(|value| value.to_string_lossy().into_owned()),
            term: non_empty_env("TERM"),
            ci: non_empty_env("CI"),
        }
    }

    /// 判断当前是否处于持续集成（CI）环境。
    #[must_use]
    pub(crate) fn is_ci(&self) -> bool {
        self.ci.as_deref().is_some_and(crate::cli::parse_env_flag)
    }

    /// 判断是否因 `NO_COLOR` 或 `TERM=dumb` 而禁用终端彩色。
    #[must_use]
    pub(crate) fn is_color_disabled(&self) -> bool {
        let has_no_color = self.no_color.as_deref().is_some_and(|raw| !raw.is_empty());
        let is_dumb_term = self
            .term
            .as_deref()
            .is_some_and(|raw| raw.trim().eq_ignore_ascii_case("dumb"));
        has_no_color || is_dumb_term
    }
}

/// 进程运行期目录路径集合。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AppPaths {
    /// 配置文件目录（存放 `config.toml`）。
    pub(crate) config_dir: PathBuf,
    /// 存放凭据文件的状态目录。
    pub(crate) state_dir: PathBuf,
    /// 缓存目录。
    pub(crate) cache: PathBuf,
}

impl AppPaths {
    /// 按显式 [`EnvSnapshot`] 解析目录布局，便于纯内存可重复测试。
    ///
    /// # Errors
    ///
    /// 当无法获取操作系统基础目录策略时返回退出码为 `1` 的 [`CliError`]。
    pub(crate) fn resolve_with_env(
        cli_config_dir: Option<&Path>,
        env: &EnvSnapshot,
    ) -> CliResult<Self> {
        let custom_config_dir = cli_config_dir
            .map(Path::to_path_buf)
            .or_else(|| env.config_dir.clone());

        if let Some(config_dir) = custom_config_dir {
            let state_dir = env
                .state_dir
                .clone()
                .unwrap_or_else(|| config_dir.join("state"));
            let cache_dir = env
                .cache_dir
                .clone()
                .unwrap_or_else(|| config_dir.join("cache"));
            return Ok(Self {
                config_dir,
                state_dir,
                cache: cache_dir,
            });
        }

        Self::platform_paths(env)
    }

    #[cfg(unix)]
    fn platform_paths(env: &EnvSnapshot) -> CliResult<Self> {
        let resolve = |base: &Option<PathBuf>, suffix: &str| {
            base.as_ref()
                .filter(|path| path.is_absolute())
                .cloned()
                .or_else(|| env.home.as_ref().map(|home| home.join(suffix)))
                .map(|path| path.join("zzu"))
                .ok_or_else(|| {
                    CliError::vault_error("无法定位用户目录", "请设置 HOME 或 --config-dir。")
                })
        };
        Ok(Self {
            config_dir: resolve(&env.xdg_config_home, ".config")?,
            state_dir: env
                .state_dir
                .clone()
                .map_or_else(|| resolve(&env.xdg_state_home, ".local/state"), Ok)?,
            cache: env
                .cache_dir
                .clone()
                .map_or_else(|| resolve(&env.xdg_cache_home, ".cache"), Ok)?,
        })
    }

    #[cfg(not(unix))]
    fn platform_paths(env: &EnvSnapshot) -> CliResult<Self> {
        let strategy = etcetera::choose_base_strategy().map_err(|error| {
            CliError::vault_error(
                format!("无法定位用户配置目录：{error}"),
                "请设置 HOME 环境变量或通过 --config-dir 显式指定目录。",
            )
        })?;

        let config_dir = strategy.config_dir().join("zzu");
        let state_dir = env.state_dir.clone().unwrap_or_else(|| {
            strategy
                .state_dir()
                .unwrap_or_else(|| strategy.data_dir())
                .join("zzu")
        });
        let cache_dir = env
            .cache_dir
            .clone()
            .unwrap_or_else(|| strategy.cache_dir().join("zzu"));

        Ok(Self {
            config_dir,
            state_dir,
            cache: cache_dir,
        })
    }

    /// 构造指向指定临时根目录的测试目录集合。
    #[must_use]
    #[cfg(test)]
    pub(crate) fn from_root(root: &Path) -> Self {
        Self {
            config_dir: root.join("config"),
            state_dir: root.join("state"),
            cache: root.join("cache"),
        }
    }

    /// 返回 `config.toml` 完整路径。
    #[must_use]
    pub(crate) fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// 返回本地凭据文件路径。
    #[must_use]
    pub(crate) fn vault_file(&self) -> PathBuf {
        self.state_dir.join("vault.json")
    }
}

/// 经四级优先级合并后的最终生效配置。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AppConfig {
    /// 生效的目标账号（未指定时交由保险库默认账号兜底）。
    pub(crate) account: Option<String>,
    /// 显式指定的输出格式；为 `None` 时由 `stdout` 是否为 TTY 自动决策。
    pub(crate) format: Option<OutputFormat>,
    /// 单次网络操作超时时限（毫秒）。
    pub(crate) timeout_ms: NonZeroU64,
    /// 生效的校园网自助服务根地址。
    pub(crate) self_service_url: String,
    /// 是否禁用全部交互提示。
    pub(crate) is_no_input: bool,
    /// 是否禁用终端彩色输出。
    pub(crate) is_no_color: bool,
    /// 是否处于 CI 环境。
    pub(crate) is_ci: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            account: None,
            format: None,
            timeout_ms: default_timeout_ms(),
            self_service_url: DEFAULT_SELF_SERVICE_URL.to_owned(),
            is_no_input: false,
            is_no_color: false,
            is_ci: false,
        }
    }
}

/// 返回默认超时毫秒数（`15000`）。
#[must_use]
pub(crate) const fn default_timeout_ms() -> NonZeroU64 {
    match NonZeroU64::new(DEFAULT_TIMEOUT_MS) {
        Some(value) => value,
        None => unreachable!(),
    }
}

/// 读取并严格解析 `config.toml`；文件不存在时返回默认配置。
///
/// # Errors
///
/// - 文件读取失败时返回退出码为 `1` 的 [`CliError`]。
/// - TOML 语法非法或包含未知字段时返回退出码为 `2` 的 [`CliError`]。
pub(crate) fn load_file_config(path: &Path) -> CliResult<FileConfig> {
    if !path.exists() {
        return Ok(FileConfig::default());
    }
    let content = fs::read_to_string(path).map_err(|error| {
        CliError::vault_error(
            format!("无法读取配置文件 {}：{error}", path.display()),
            "请检查配置文件访问权限。",
        )
    })?;
    toml::from_str(&content).map_err(|error| {
        CliError::invalid_input(
            format!("配置文件 {} 格式无效或包含未知键：{error}", path.display()),
            "请修正 config.toml 字段名与取值类型后重试。",
        )
    })
}

/// 在配置锁内读取并更新最新配置。需要同时修改凭据时，先获取凭据锁。
pub(crate) fn update_file_config(
    paths: &AppPaths,
    change: impl FnOnce(&mut FileConfig),
) -> CliResult<()> {
    let _lock = lock_private_file(&paths.config_dir, ".config.lock")?;
    let path = paths.config_file();
    let current = load_file_config(&path)?;
    let mut config = current.clone();
    change(&mut config);
    if config == current {
        return Ok(());
    }
    let serialized = toml::to_string_pretty(&config).map_err(|error| {
        CliError::vault_error(
            format!("序列化配置失败：{error}"),
            "请检查配置项内容后重试。",
        )
    })?;
    atomic_write_private_file(&path, serialized.as_bytes())
}

/// 按 `Flags > Env > config.toml > Default` 四级优先级合并生成 [`AppConfig`]。
///
/// # Errors
///
/// 当 `ZZU_FORMAT` 或 `ZZU_TIMEOUT_MS` 环境变量取值非法时，返回退出码为 `2` 的 [`CliError`]。
pub(crate) fn merge_config(
    global: &GlobalArgs,
    env: &EnvSnapshot,
    file: &FileConfig,
) -> CliResult<AppConfig> {
    let account = global
        .account
        .clone()
        .filter(|text| !text.trim().is_empty())
        .or_else(|| env.account.clone())
        .or_else(|| file.default_account.clone());

    let format = resolve_format(global, env)?.or(file.format);
    let timeout_ms = if let Some(ms) = global.timeout_ms {
        ms
    } else if let Some(raw_ms) = env.timeout_ms.as_deref() {
        NonZeroU64::from_str(raw_ms.trim()).map_err(|_| {
            CliError::invalid_input(
                format!("环境变量 ZZU_TIMEOUT_MS 取值无效：{raw_ms}"),
                "请设置正整数毫秒值（例如 15000）。",
            )
        })?
    } else {
        file.timeout_ms.unwrap_or_else(default_timeout_ms)
    };

    let self_service_url = env
        .self_service_url
        .clone()
        .or_else(|| file.network.self_service_url.clone())
        .unwrap_or_else(|| DEFAULT_SELF_SERVICE_URL.to_owned());

    let is_env_no_input = env
        .no_input
        .as_deref()
        .is_some_and(crate::cli::parse_env_flag);
    let is_no_input = global.is_no_input || is_env_no_input;
    let is_no_color = global.is_no_color || env.is_color_disabled();

    Ok(AppConfig {
        account,
        format,
        timeout_ms,
        self_service_url,
        is_no_input,
        is_no_color,
        is_ci: env.is_ci(),
    })
}

/// 在配置文件可用之前也能按相同优先级选择错误输出格式。
pub(crate) fn resolve_format(
    global: &GlobalArgs,
    env: &EnvSnapshot,
) -> CliResult<Option<OutputFormat>> {
    let mut flags = [
        global.is_json.then_some(OutputFormat::Json),
        global.is_plain.then_some(OutputFormat::Plain),
    ]
    .into_iter()
    .flatten()
    .chain(global.format.iter().copied());
    let format = flags.next();
    if flags.any(|flag| Some(flag) != format) {
        return Err(CliError::invalid_input(
            "指定了互相冲突的输出格式",
            "请只选择一种格式（--json、--plain 或 --format）。",
        ));
    }
    match (format, global.fields.is_empty()) {
        (Some(OutputFormat::Json | OutputFormat::Ndjson), _) | (Some(_), true) => Ok(format),
        (Some(_), false) => Err(CliError::invalid_input(
            "--fields 仅支持 JSON 或 NDJSON",
            "请使用 --format json 或 --format ndjson。",
        )),
        (None, false) => Ok(Some(OutputFormat::Json)),
        (None, true) => env.format.as_deref().map(parse_output_format).transpose(),
    }
}

pub(crate) fn parse_output_format(raw: &str) -> CliResult<OutputFormat> {
    clap::ValueEnum::from_str(raw.trim(), true).map_err(|_| {
        CliError::invalid_input(
            format!("环境变量 ZZU_FORMAT 取值无效：{raw}"),
            "支持的输出格式为 table、plain、json、ndjson、md、ics。",
        )
    })
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::error::ErrorCode;

    #[test]
    fn merge_config_respects_four_level_precedence() {
        let file = FileConfig {
            default_account: Some("202400000001".to_owned()),
            format: Some(OutputFormat::Md),
            timeout_ms: NonZeroU64::new(8000),
            network: NetworkConfig {
                self_service_url: Some("http://file-self.test/Self".to_owned()),
            },
        };

        let env = EnvSnapshot {
            account: Some("202400000002".to_owned()),
            format: Some("ndjson".to_owned()),
            timeout_ms: Some("12000".to_owned()),
            self_service_url: Some("http://env-self.test/Self".to_owned()),
            ci: Some("true".to_owned()),
            ..EnvSnapshot::default()
        };

        let global = GlobalArgs {
            account: Some("202400000003".to_owned()),
            is_json: true,
            timeout_ms: NonZeroU64::new(5000),
            ..GlobalArgs::default()
        };

        let merged = merge_config(&global, &env, &file).expect("merge config");
        assert_eq!(merged.account.as_deref(), Some("202400000003"));
        assert_eq!(merged.format, Some(OutputFormat::Json));
        assert_eq!(merged.timeout_ms.get(), 5000);
        assert_eq!(merged.self_service_url, "http://env-self.test/Self");
        assert!(merged.is_ci);

        // 无命令行标志时退回环境变量，再退回配置文件与默认值。
        let from_env = merge_config(&GlobalArgs::default(), &env, &file).expect("env fallback");
        assert_eq!(from_env.account.as_deref(), Some("202400000002"));
        assert_eq!(from_env.format, Some(OutputFormat::Ndjson));
        assert_eq!(from_env.timeout_ms.get(), 12000);

        let from_file = merge_config(&GlobalArgs::default(), &EnvSnapshot::default(), &file)
            .expect("file fallback");
        assert_eq!(from_file.account.as_deref(), Some("202400000001"));
        assert_eq!(from_file.format, Some(OutputFormat::Md));
        assert_eq!(from_file.timeout_ms.get(), 8000);
        assert_eq!(from_file.self_service_url, "http://file-self.test/Self");

        let defaults = merge_config(
            &GlobalArgs::default(),
            &EnvSnapshot::default(),
            &FileConfig::default(),
        )
        .expect("defaults");
        assert_eq!(defaults.format, None);
        assert_eq!(defaults.timeout_ms.get(), DEFAULT_TIMEOUT_MS);
        assert_eq!(defaults.self_service_url, DEFAULT_SELF_SERVICE_URL);

        for bad_timeout in ["0", "-5", "abc"] {
            let bad_env = EnvSnapshot {
                timeout_ms: Some(bad_timeout.to_owned()),
                ..EnvSnapshot::default()
            };
            let err =
                merge_config(&GlobalArgs::default(), &bad_env, &FileConfig::default()).unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidInput, "{bad_timeout}");
        }

        let bad_format_env = EnvSnapshot {
            format: Some("yaml".to_owned()),
            ..EnvSnapshot::default()
        };
        let fmt_err = merge_config(
            &GlobalArgs::default(),
            &bad_format_env,
            &FileConfig::default(),
        )
        .unwrap_err();
        assert_eq!(fmt_err.code(), ErrorCode::InvalidInput);
    }

    #[test]
    fn concurrent_config_updates_read_the_latest_value() {
        const WORKERS: usize = 8;
        let temp = TempDir::new().unwrap();
        let paths = AppPaths::from_root(temp.path());
        let start = std::sync::Barrier::new(WORKERS);
        std::thread::scope(|scope| {
            for _ in 0..WORKERS {
                scope.spawn(|| {
                    start.wait();
                    update_file_config(&paths, |config| {
                        let previous = config.timeout_ms.map_or(0, NonZeroU64::get);
                        config.timeout_ms = NonZeroU64::new(previous + 1);
                    })
                    .unwrap();
                });
            }
        });
        let config = load_file_config(&paths.config_file()).unwrap();
        assert_eq!(config.timeout_ms, NonZeroU64::new(WORKERS as u64));
    }

    #[test]
    fn load_file_config_rejects_unknown_keys_with_exit_code_2() {
        let dir = TempDir::new().expect("temp dir");
        let file_path = dir.path().join("config.toml");
        fs::write(&file_path, "unknown_key = 123\n").expect("write invalid config");

        let err = load_file_config(&file_path).expect_err("must reject unknown key");
        assert_eq!(err.exit_code(), crate::error::EXIT_INVALID_INPUT);
        assert_eq!(err.code(), ErrorCode::InvalidInput);
    }

    #[test]
    #[cfg(unix)]
    fn unix_paths_use_snapshot_and_ignore_relative_xdg_paths() {
        let env = EnvSnapshot {
            home: Some("/home/test".into()),
            xdg_config_home: Some("/cfg".into()),
            xdg_state_home: Some("/data".into()),
            xdg_cache_home: Some("relative".into()),
            ..EnvSnapshot::default()
        };
        let paths = AppPaths::resolve_with_env(None, &env).unwrap();
        assert_eq!(paths.config_dir, Path::new("/cfg/zzu"));
        assert_eq!(paths.state_dir, Path::new("/data/zzu"));
        assert_eq!(paths.cache, Path::new("/home/test/.cache/zzu"));
    }

    #[test]
    fn no_color_depends_only_on_raw_nonempty_values() {
        for value in ["", " ", "0", "false"] {
            let snapshot = EnvSnapshot {
                no_color: Some(value.into()),
                ..Default::default()
            };
            assert_eq!(snapshot.is_color_disabled(), !value.is_empty());
        }
    }

    #[test]
    fn custom_config_dir_redirects_state_and_cache() {
        let dir = TempDir::new().expect("temp dir");
        let paths = AppPaths::resolve_with_env(Some(dir.path()), &EnvSnapshot::default())
            .expect("resolve custom paths");

        assert_eq!(paths.config_dir, dir.path());
        assert_eq!(paths.state_dir, dir.path().join("state"));
        assert_eq!(paths.cache, dir.path().join("cache"));
        assert_eq!(paths.vault_file(), paths.state_dir.join("vault.json"));
    }
}
