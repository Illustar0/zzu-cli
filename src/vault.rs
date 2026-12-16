//! 本地多账号凭据与私有文件读写。

use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, DirBuilder, OpenOptions},
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
};

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{
    config::AppPaths,
    error::{CliError, CliResult},
};

const MAX_PENDING_ORDERS: usize = 10;
/// 保险库的公开内存态多账号集合。
///
/// 该类型刻意不实现 `Serialize` 与 `Deserialize`，从编译期阻止外部模块将其序列化至输出流。
#[derive(Clone, Default)]
pub(crate) struct VaultPayload {
    /// 默认操作账号（学号或工号）。
    pub(crate) default_account: Option<String>,
    /// 以账号为键的有序多账号凭据映射。
    pub(crate) accounts: BTreeMap<String, AccountRecord>,
}

impl fmt::Debug for VaultPayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VaultPayload")
            .field("default_account", &self.default_account)
            .field("account_count", &self.accounts.len())
            .finish()
    }
}

impl VaultPayload {
    /// 按指定账号或默认账号解析目标 [`AccountRecord`] 只读引用。
    #[must_use]
    pub(crate) fn resolve_account(&self, requested: Option<&str>) -> Option<&AccountRecord> {
        if let Some(account) = requested {
            return self.accounts.get(account);
        }
        if let Some(default_account) = self.default_account.as_deref()
            && let Some(record) = self.accounts.get(default_account)
        {
            return Some(record);
        }
        if self.accounts.len() == 1 {
            return self.accounts.values().next();
        }
        None
    }

    /// 按指定账号或默认账号解析目标 [`AccountRecord`] 可变引用。
    pub(crate) fn resolve_account_mut(
        &mut self,
        requested: Option<&str>,
    ) -> Option<&mut AccountRecord> {
        let key = if let Some(account) = requested {
            account.to_owned()
        } else if let Some(default_account) = self.default_account.as_deref()
            && self.accounts.contains_key(default_account)
        {
            default_account.to_owned()
        } else if self.accounts.len() == 1 {
            self.accounts.keys().next()?.clone()
        } else {
            return None;
        };
        self.accounts.get_mut(&key)
    }
}

/// 单个校园账号的内存态凭据与会话记录。
///
/// 该类型刻意不实现 `Serialize` 与 `Deserialize`，且 [`fmt::Debug`] 隐藏全部密码与令牌原文。
#[derive(Clone)]
pub(crate) struct AccountRecord {
    /// 学号或工号。
    pub(crate) account: String,
    /// 该账号在本机的设备标识。原样复用已保存的值，以保留 CAS 设备信任。
    pub(crate) device_id: String,
    /// 令牌过期时是否允许自动使用已存 CAS 密码重登。
    pub(crate) is_auto_relogin_enabled: bool,
    /// 可选保存的 CAS 登录密码。
    pub(crate) cas_password: Option<SecretString>,
    /// 缓存的统一身份认证 JWT 令牌对。
    pub(crate) tokens: Option<zzu::auth::Tokens>,
    /// 可选保存的独立校园网认证账号。
    pub(crate) net_account: Option<String>,
    /// 可选保存的校园网密码。
    pub(crate) net_password: Option<SecretString>,
    /// 可选保存的一卡通 6 位支付密码。
    pub(crate) payment_password: Option<SecretString>,
    /// 当前账号保存的本地默认宿舍房间号。
    pub(crate) default_room: Option<zzu::ecard::RoomId>,
    /// 最近创建的待支付校园卡充值订单队列（FIFO 上限 10 笔）。
    pub(crate) pending_orders: Vec<zzu::ecard::RechargeOrder>,
}

impl AccountRecord {
    /// 创建账号记录，设备标识由 `zzu-cli-` 前缀和小写、带连字符的 UUID v4 组成。
    /// 默认开启自动重登，可通过 `--no-auto-relogin` 关闭。
    #[must_use]
    pub(crate) fn new(account: impl Into<String>) -> Self {
        Self {
            account: account.into(),
            device_id: format!("zzu-cli-{}", Uuid::new_v4()),
            is_auto_relogin_enabled: true,
            cas_password: None,
            tokens: None,
            net_account: None,
            net_password: None,
            payment_password: None,
            default_room: None,
            pending_orders: Vec::new(),
        }
    }

    /// 向待支付订单队列尾插新订单，自动去重同订单号并保持 FIFO 上限 10 笔。
    pub(crate) fn record_pending_order(&mut self, order: zzu::ecard::RechargeOrder) {
        self.pending_orders
            .retain(|existing| existing.id() != order.id());
        self.pending_orders.push(order);
        if self.pending_orders.len() > MAX_PENDING_ORDERS {
            let overflow = self.pending_orders.len() - MAX_PENDING_ORDERS;
            self.pending_orders.drain(0..overflow);
        }
    }

    /// 按公开订单流水号检索已缓存的 [`zzu::ecard::RechargeOrder`]。
    #[must_use]
    pub(crate) fn find_pending_order(&self, order_id: &str) -> Option<&zzu::ecard::RechargeOrder> {
        self.pending_orders
            .iter()
            .find(|order| order.id() == order_id)
    }
}

impl fmt::Debug for AccountRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccountRecord")
            .field("account", &self.account)
            .field("device_id", &self.device_id)
            .field("is_auto_relogin_enabled", &self.is_auto_relogin_enabled)
            .field("has_cas_password", &self.cas_password.is_some())
            .field("has_tokens", &self.tokens.is_some())
            .field("net_account", &self.net_account)
            .field("has_net_password", &self.net_password.is_some())
            .field("has_payment_password", &self.payment_password.is_some())
            .field("default_room", &self.default_room)
            .field("pending_order_count", &self.pending_orders.len())
            .finish()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PersistedVaultPayload {
    #[serde(default)]
    default_account: Option<String>,
    #[serde(default)]
    accounts: BTreeMap<String, PersistedAccountRecord>,
}

const fn default_auto_relogin() -> bool {
    true
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PersistedAccountRecord {
    account: String,
    device_id: String,
    #[serde(default = "default_auto_relogin")]
    is_auto_relogin_enabled: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_secret"
    )]
    cas_password: Option<SecretString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tokens: Option<zzu::auth::Tokens>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    net_account: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_secret"
    )]
    net_password: Option<SecretString>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_secret"
    )]
    payment_password: Option<SecretString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default_room: Option<zzu::ecard::RoomId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_orders: Vec<zzu::ecard::RechargeOrder>,
}

#[allow(clippy::ref_option)]
fn serialize_optional_secret<S: serde::Serializer>(
    secret: &Option<SecretString>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match secret {
        Some(value) => serializer.serialize_some(value.expose_secret()),
        None => serializer.serialize_none(),
    }
}

impl From<&VaultPayload> for PersistedVaultPayload {
    fn from(payload: &VaultPayload) -> Self {
        let accounts = payload
            .accounts
            .iter()
            .map(|(key, record)| {
                (
                    key.clone(),
                    PersistedAccountRecord {
                        account: record.account.clone(),
                        device_id: record.device_id.clone(),
                        is_auto_relogin_enabled: record.is_auto_relogin_enabled,
                        cas_password: record.cas_password.clone(),
                        tokens: record.tokens.clone(),
                        net_account: record.net_account.clone(),
                        net_password: record.net_password.clone(),
                        payment_password: record.payment_password.clone(),
                        default_room: record.default_room.clone(),
                        pending_orders: record.pending_orders.clone(),
                    },
                )
            })
            .collect();
        Self {
            default_account: payload.default_account.clone(),
            accounts,
        }
    }
}

impl From<PersistedVaultPayload> for VaultPayload {
    fn from(persisted: PersistedVaultPayload) -> Self {
        let accounts = persisted
            .accounts
            .into_iter()
            .map(|(key, record)| {
                (
                    key,
                    AccountRecord {
                        account: record.account,
                        device_id: record.device_id,
                        is_auto_relogin_enabled: record.is_auto_relogin_enabled,
                        cas_password: record.cas_password,
                        tokens: record.tokens,
                        net_account: record.net_account,
                        net_password: record.net_password,
                        payment_password: record.payment_password,
                        default_room: record.default_room,
                        pending_orders: record.pending_orders,
                    },
                )
            })
            .collect();
        Self {
            default_account: persisted.default_account,
            accounts,
        }
    }
}

/// 保存在状态目录中的明文凭据。
#[derive(Debug)]
pub(crate) struct VaultStore {
    paths: AppPaths,
}

impl VaultStore {
    /// 在远端操作完成后读取最新快照，只合并本次操作负责的字段。
    ///
    /// # Errors
    /// 读取、合并或原子写入失败时返回错误。
    pub(crate) fn update<T>(
        &self,
        change: impl FnOnce(&mut VaultPayload) -> CliResult<T>,
    ) -> CliResult<T> {
        self.lock()?.update(change)
    }

    /// 跨凭据与默认账号配置写入保持互斥，网络请求和交互必须在加锁前完成。
    pub(crate) fn lock(&self) -> CliResult<LockedVault<'_>> {
        Ok(LockedVault {
            store: self,
            _lock: lock_private_file(&self.paths.state_dir, ".vault.lock")?,
        })
    }

    /// 使用指定的应用目录。
    #[must_use]
    pub(crate) fn new(paths: AppPaths) -> Self {
        Self { paths }
    }

    /// 判断凭据文件是否存在。
    #[must_use]
    pub(crate) fn exists(&self) -> bool {
        self.paths.vault_file().exists()
    }

    /// 读取凭据，文件不存在时返回空集合。
    ///
    /// # Errors
    ///
    /// 文件权限过宽、读取失败或格式无效时返回凭据错误。
    pub(crate) fn load(&self) -> CliResult<VaultPayload> {
        let path = self.paths.vault_file();
        let read_error = |error| {
            CliError::vault_error(
                format!("无法读取凭据文件 {}：{error}", path.display()),
                "请检查凭据文件权限。",
            )
        };
        let mut file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(VaultPayload::default());
            }
            Err(error) => return Err(read_error(error)),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if file.metadata().map_err(read_error)?.permissions().mode() & 0o077 != 0 {
                return Err(CliError::vault_error(
                    "凭据文件权限过宽",
                    format!(
                        "请执行 chmod 600 {} 收紧凭据文件权限后重试。",
                        path.display()
                    ),
                ));
            }
        }
        let mut bytes = Zeroizing::new(Vec::new());
        file.read_to_end(&mut bytes).map_err(read_error)?;
        serde_json::from_slice::<PersistedVaultPayload>(&bytes)
            .map(VaultPayload::from)
            .map_err(|_| {
                CliError::vault_error("凭据文件格式无效", "请检查 vault.json 或从备份恢复。")
            })
    }

    #[cfg(test)]
    pub(crate) fn save(&self, payload: &VaultPayload) -> CliResult<()> {
        self.lock()?.save(payload)
    }
}

pub(crate) struct LockedVault<'a> {
    store: &'a VaultStore,
    _lock: fs::File,
}

impl LockedVault<'_> {
    pub(crate) fn update<T>(
        &self,
        change: impl FnOnce(&mut VaultPayload) -> CliResult<T>,
    ) -> CliResult<T> {
        let mut payload = self.store.load()?;
        let result = change(&mut payload)?;
        self.save(&payload)?;
        Ok(result)
    }

    fn save(&self, payload: &VaultPayload) -> CliResult<()> {
        let bytes = Zeroizing::new(
            serde_json::to_vec(&PersistedVaultPayload::from(payload))
                .map_err(|_| CliError::vault_error("凭据序列化失败", "请检查账号数据。"))?,
        );
        atomic_write_private_file(&self.store.paths.vault_file(), &bytes)
    }
}

// 数据文件会被 rename 替换，所有写入者必须锁定同一个永久保留的伴生文件。
pub(crate) fn lock_private_file(dir: &Path, name: &str) -> CliResult<fs::File> {
    ensure_private_dir(dir)?;
    let path = dir.join(name);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock_error = |error| {
        CliError::vault_error(
            format!("无法获取文件锁 {}：{error}", path.display()),
            "请检查目录权限和文件系统锁支持。",
        )
    };
    let file = options.open(&path).map_err(lock_error)?;
    file.lock().map_err(lock_error)?;
    Ok(file)
}

/// 确保目标目录存在，并在 Unix 平台上收紧目录权限为 `0o700`。
///
/// # Errors
///
/// 目录创建或权限设置失败时返回退出码为 `1` 的 [`CliError`]。
pub(crate) fn ensure_private_dir(dir: &Path) -> CliResult<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir).map_err(|error| {
        CliError::vault_error(
            format!("无法创建目录 {}：{error}", dir.display()),
            "请检查目录权限或通过 --config-dir 指定可写路径。",
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|error| {
            CliError::vault_error(
                format!("无法设置目录 {} 权限为 0700：{error}", dir.display()),
                "请检查文件系统是否支持 POSIX 权限。",
            )
        })?;
    }
    Ok(())
}

/// 通过同目录 `0600` 临时文件、`sync_all` 同步写入与原子 `rename` 保存敏感文件。
///
/// 写入中途任何步骤失败时均自动清理残留临时文件，避免目录中遗留 `.tmp` 垃圾文件。
///
/// # Errors
///
/// 父目录创建、临时文件打开、写入、刷盘或原子重命名失败时返回退出码为 `1` 的 [`CliError`]。
pub(crate) fn atomic_write_private_file(target: &Path, bytes: &[u8]) -> CliResult<()> {
    let parent = target.parent().ok_or_else(|| {
        CliError::vault_error(
            format!("目标路径 {} 缺少父目录", target.display()),
            "请提供包含父目录的有效文件路径。",
        )
    })?;
    ensure_private_dir(parent)?;

    let tmp_path = unique_temp_path(parent, target)?;
    let write_result = write_and_sync_private(&tmp_path, bytes);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(error);
    }

    if let Err(error) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CliError::vault_error(
            format!("原子替换文件 {} 失败：{error}", target.display()),
            "请检查目标目录挂载状态与磁盘空间。",
        ));
    }

    #[cfg(unix)]
    fs::File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(|error| {
            CliError::vault_error(format!("同步凭据目录失败：{error}"), "请检查存储设备状态。")
        })?;
    Ok(())
}

fn unique_temp_path(parent: &Path, target: &Path) -> CliResult<PathBuf> {
    let base_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("vault");
    let hex_suffix = Uuid::new_v4().simple();
    let candidate = parent.join(format!(".{base_name}.tmp.{hex_suffix}"));
    if candidate.exists() {
        return Err(CliError::vault_error(
            "临时文件名冲突",
            "请重试当前写入操作。",
        ));
    }
    Ok(candidate)
}

fn write_and_sync_private(path: &Path, bytes: &[u8]) -> CliResult<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|error| {
        CliError::vault_error(
            format!("无法以 0600 权限创建临时文件 {}：{error}", path.display()),
            "请检查目录权限与磁盘空间。",
        )
    })?;
    file.write_all(bytes).map_err(|error| {
        CliError::vault_error(
            format!("写入临时文件失败：{error}"),
            "请检查磁盘剩余空间后重试。",
        )
    })?;
    file.sync_all().map_err(|error| {
        CliError::vault_error(
            format!("同步临时文件至磁盘失败：{error}"),
            "请检查存储设备状态后重试。",
        )
    })?;
    Ok(())
}

/// 从输入流读取一行敏感口令，仅剥离末尾 `\r`/`\n` 换行符（保留首尾合法空格）。
///
/// # Errors
///
/// - 读取输入流 I/O 失败时返回退出码为 `1` 的 [`CliError`]。
/// - 剥离换行后为空字符串时返回退出码为 `2`（`invalid_input`）的 [`CliError`]。
pub(crate) fn read_secret_from_reader<R: BufRead>(
    reader: &mut R,
    label: &str,
) -> CliResult<SecretString> {
    let mut line = Zeroizing::new(String::new());
    reader.read_line(&mut line).map_err(|error| {
        CliError::vault_error(
            format!("读取{label}输入流失败：{error}"),
            "请检查管道或标准输入是否可读。",
        )
    })?;
    trim_trailing_newlines_into_secret(&line, label)
}

/// 从指定路径读取敏感口令文件，仅剥离末尾 `\r`/`\n` 换行符并保留首尾空格。
///
/// # Errors
///
/// - 文件不存在或无法读取时返回退出码为 `2`（`invalid_input`）的 [`CliError`]。
/// - 剥离换行后为空字符串时返回退出码为 `2`（`invalid_input`）的 [`CliError`]。
pub(crate) fn read_secret_from_file(path: &Path, label: &str) -> CliResult<SecretString> {
    let content = Zeroizing::new(fs::read_to_string(path).map_err(|error| {
        CliError::invalid_input(
            format!("无法读取{label}文件 {}：{error}", path.display()),
            "请确认密码文件路径存在且权限可读。",
        )
    })?);
    trim_trailing_newlines_into_secret(&content, label)
}

fn trim_trailing_newlines_into_secret(raw: &str, label: &str) -> CliResult<SecretString> {
    let stripped = raw.trim_end_matches(['\r', '\n']);
    if stripped.is_empty() {
        return Err(CliError::invalid_input(
            format!("{label}不能为空"),
            "请提供非空密码（支持首尾空格字符）。",
        ));
    }
    Ok(SecretString::from(stripped.to_owned()))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use tempfile::TempDir;

    use super::*;

    fn sample_payload() -> VaultPayload {
        let mut record = AccountRecord::new("202400000001");
        record.is_auto_relogin_enabled = true;
        record.cas_password = Some(SecretString::from("  SuperSecret!  "));
        record.payment_password = Some(SecretString::from("654321"));
        record.net_account = Some("202400000001@cmcc".to_owned());
        record.net_password = Some(SecretString::from("net-secret-pw"));
        record.default_room = Some("1-2--3-301".parse().expect("valid room"));
        let mut payload = VaultPayload {
            default_account: Some("202400000001".to_owned()),
            accounts: BTreeMap::new(),
        };
        payload.accounts.insert(record.account.clone(), record);
        payload
    }

    #[test]
    fn concurrent_updates_preserve_every_account() {
        const WORKERS: usize = 8;
        const ROUNDS: usize = 16;
        let temp = TempDir::new().unwrap();
        let paths = AppPaths::from_root(temp.path());
        let store = VaultStore::new(paths);
        let start = std::sync::Barrier::new(WORKERS);
        std::thread::scope(|scope| {
            for worker in 0..WORKERS {
                let store = &store;
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for round in 0..ROUNDS {
                        let account = format!("{worker}-{round}");
                        store
                            .update(|payload| {
                                payload
                                    .accounts
                                    .insert(account.clone(), AccountRecord::new(account));
                                Ok(())
                            })
                            .unwrap();
                    }
                });
            }
        });
        assert_eq!(store.load().unwrap().accounts.len(), WORKERS * ROUNDS);
    }

    #[test]
    fn vault_writes_0600_and_secret_debug_is_redacted() {
        let temp = TempDir::new().expect("temp dir");
        let paths = AppPaths::from_root(temp.path());
        let store = VaultStore::new(paths.clone());

        let payload = sample_payload();
        let debug_text = format!("{payload:?} {:?}", payload.accounts["202400000001"]);
        for secret in ["SuperSecret!", "654321", "net-secret-pw"] {
            assert!(!debug_text.contains(secret), "Debug leaked {secret}");
        }

        store.save(&payload).expect("save");
        let loaded = store.load().expect("load");
        let record = &loaded.accounts["202400000001"];
        assert_eq!(
            record.cas_password.as_ref().unwrap().expose_secret(),
            "  SuperSecret!  "
        );
        assert_eq!(
            record.net_password.as_ref().unwrap().expose_secret(),
            "net-secret-pw"
        );
        assert_eq!(
            record.payment_password.as_ref().unwrap().expose_secret(),
            "654321"
        );
        let vault_path = paths.vault_file();
        assert!(vault_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&vault_path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
            assert_eq!(
                fs::metadata(&paths.state_dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
    }

    #[test]
    fn secret_reader_preserves_leading_and_trailing_spaces_while_stripping_newlines() {
        let mut cursor = Cursor::new(b"  pass with spaces  \r\n");
        let secret = read_secret_from_reader(&mut cursor, "密码").expect("read secret");
        assert_eq!(secret.expose_secret(), "  pass with spaces  ");

        let mut empty = Cursor::new(b"\r\n");
        let err = read_secret_from_reader(&mut empty, "密码").expect_err("empty must fail");
        assert_eq!(err.exit_code(), crate::error::EXIT_INVALID_INPUT);
    }

    #[test]
    fn new_account_uses_prefixed_uuid_v4_and_enables_auto_relogin() {
        let fresh = AccountRecord::new("202400000009");
        assert!(fresh.is_auto_relogin_enabled);
        let suffix = fresh
            .device_id
            .strip_prefix("zzu-cli-")
            .expect("CLI prefix");
        let uuid = Uuid::parse_str(suffix).expect("valid UUID");
        assert_eq!(uuid.get_version_num(), 4);
        assert_eq!(suffix, uuid.to_string());
    }

    #[test]
    fn legacy_accounts_keep_device_ids_and_default_to_auto_relogin() {
        let raw_json = r#"{"accounts": {
            "a": {"account":"a","deviceId":"dev-1"},
            "b": {"account":"b","deviceId":"550e8400-e29b-41d4-a716-446655440000"}
        }}"#;
        let persisted: PersistedVaultPayload =
            serde_json::from_str(raw_json).expect("deserialize legacy vault");
        let payload = VaultPayload::from(persisted);
        assert!(payload.accounts["a"].is_auto_relogin_enabled);
        assert_eq!(payload.accounts["a"].device_id, "dev-1");
        assert_eq!(
            payload.accounts["b"].device_id,
            "550e8400-e29b-41d4-a716-446655440000"
        );
    }

    #[test]
    fn resolve_account_handles_explicit_default_stale_default_and_multi_account_ambiguity() {
        let mut payload = VaultPayload::default();
        assert!(payload.resolve_account(None).is_none());

        payload
            .accounts
            .insert("A".to_owned(), AccountRecord::new("A"));
        // 仅有一个账号时，即使 default_account 为空或指向已删除账号也自动回退至唯一账号。
        assert_eq!(
            payload
                .resolve_account(None)
                .map(|rec| rec.account.as_str()),
            Some("A")
        );
        payload.default_account = Some("STALE".to_owned());
        assert_eq!(
            payload
                .resolve_account(None)
                .map(|rec| rec.account.as_str()),
            Some("A")
        );
        // 显式指定不存在的账号时绝不能静默错绑到其他已存账号。
        assert!(payload.resolve_account(Some("MISSING")).is_none());
        assert!(payload.resolve_account_mut(Some("MISSING")).is_none());

        // 多账号且无有效 default_account 时拒绝猜测；设置有效 default_account 后精确命中。
        payload
            .accounts
            .insert("B".to_owned(), AccountRecord::new("B"));
        assert!(payload.resolve_account(None).is_none());
        assert!(payload.resolve_account_mut(None).is_none());

        payload.default_account = Some("B".to_owned());
        assert_eq!(
            payload
                .resolve_account(None)
                .map(|rec| rec.account.as_str()),
            Some("B")
        );
        assert_eq!(
            payload
                .resolve_account_mut(Some("A"))
                .map(|rec| rec.account.as_str()),
            Some("A")
        );
    }

    #[test]
    fn pending_orders_deduplicates_by_id_and_enforces_fifo_capacity() {
        use crate::session::test_util::make_test_recharge_order;

        let mut record = AccountRecord::new("202400000001");
        for idx in 1..=10_u32 {
            record
                .record_pending_order(make_test_recharge_order(&format!("ORD-{idx:02}"), idx * 10));
        }
        // 重新写入 ORD-01 应刷新其队尾顺序并更新金额，后续新订单应淘汰 ORD-02 与 ORD-03。
        record.record_pending_order(make_test_recharge_order("ORD-01", 99));
        record.record_pending_order(make_test_recharge_order("ORD-11", 110));
        record.record_pending_order(make_test_recharge_order("ORD-12", 120));

        assert_eq!(record.pending_orders.len(), MAX_PENDING_ORDERS);
        assert!(record.find_pending_order("ORD-02").is_none());
        assert!(record.find_pending_order("ORD-03").is_none());
        assert_eq!(
            record.find_pending_order("ORD-01").unwrap().amount(),
            rust_decimal::Decimal::from(99)
        );
        assert_eq!(
            record.find_pending_order("ORD-12").unwrap().amount(),
            rust_decimal::Decimal::from(120)
        );
    }
}
