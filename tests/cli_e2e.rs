//! 真实 `zzu` 二进制子进程黑盒端到端集成测试。
//!
//! 所有用例均通过 `tempfile::TempDir` 与 `ZZU_CONFIG_DIR` 完全隔离宿主机配置目录，
//! 清除外部 `ZZU_*` 环境变量，全程离线运行。

#![forbid(unsafe_code)]

use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use jiff::Timestamp;
use serde_json::{Value, json};
use tempfile::TempDir;
use zzu::auth::Tokens;
const EXIT_OK: u8 = 0;
const EXIT_INVALID_INPUT: u8 = 2;
const EXIT_AUTH_REQUIRED: u8 = 3;
const EXIT_NOT_FOUND: u8 = 7;

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CliErrorEnvelope {
    code: String,
    exit_code: u8,
    message: String,
    remediation: String,
    #[serde(default)]
    next_commands: Vec<String>,
    human_action_required: bool,
}

const BIN_PATH: &str = env!("CARGO_BIN_EXE_zzu");

/// 构造隔离环境的 `zzu` 子进程命令，确保不读取宿主机目录或外部 `ZZU_*` 变量。
fn zzu_cmd(config_dir: &Path) -> Command {
    let mut cmd = Command::new(BIN_PATH);
    for var in [
        "ZZU_ACCOUNT",
        "ZZU_FORMAT",
        "ZZU_NO_INPUT",
        "ZZU_TIMEOUT_MS",
        "ZZU_CONFIG_DIR",
        "ZZU_STATE_DIR",
        "ZZU_CACHE_DIR",
        "ZZU_SELF_SERVICE_URL",
        "ZZU_PASSWORD_FILE",
        "ZZU_NET_PASSWORD_FILE",
        "ZZU_PAYMENT_PASSWORD_FILE",
    ] {
        cmd.env_remove(var);
    }
    cmd.env("ZZU_CONFIG_DIR", config_dir);
    cmd
}

fn run_zzu(config_dir: &Path, args: &[&str]) -> Output {
    zzu_cmd(config_dir)
        .args(args)
        .output()
        .expect("spawn zzu binary")
}

fn exit_code_u8(output: &Output) -> u8 {
    let raw = output
        .status
        .code()
        .expect("process exited with status code");
    u8::try_from(raw).expect("exit code fits in u8")
}

fn parse_error_envelope(output: &Output) -> CliErrorEnvelope {
    assert_eq!(
        output.stdout,
        Vec::<u8>::new(),
        "非零退出码下 stdout 必须保持 0 字节，实际输出：{}",
        String::from_utf8_lossy(&output.stdout)
    );
    serde_json::from_slice(&output.stderr).unwrap_or_else(|err| {
        panic!(
            "stderr 必须为合法 CliErrorEnvelope JSON（{err}），实际内容：{}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn make_future_tokens() -> Tokens {
    let now = Timestamp::now().as_second();
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let user_payload = URL_SAFE_NO_PAD.encode(json!({ "exp": now + 7200 }).to_string());
    let refresh_payload = URL_SAFE_NO_PAD.encode(json!({ "exp": now + 86_400 }).to_string());
    Tokens {
        user_token: format!("{header}.{user_payload}.e2e_user_sig"),
        refresh_token: format!("{header}.{refresh_payload}.e2e_refresh_sig"),
    }
}

#[cfg(unix)]
#[test]
fn broken_pipe_is_quiet_but_read_only_stdout_reports_local_io() {
    let temp = TempDir::new().unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let broken = zzu_cmd(temp.path())
        .arg("schema")
        .stdout(writer)
        .output()
        .unwrap();
    assert_eq!(exit_code_u8(&broken), EXIT_OK);
    assert_eq!(broken.stderr, Vec::<u8>::new());

    let read_only = fs::File::open("/dev/null").unwrap();
    let failed = zzu_cmd(temp.path())
        .arg("schema")
        .stdout(read_only)
        .output()
        .unwrap();
    assert_eq!(exit_code_u8(&failed), 1);
    assert_eq!(parse_error_envelope(&failed).code, "local_io");
}

#[test]
fn success_commands_exit_zero_with_clean_stderr() {
    let temp = TempDir::new().expect("temp dir");

    for args in [
        &["--help"][..],
        &["--version"][..],
        &["auth", "status"][..],
        &["schema"][..],
        &["schema", "eas", "timetable"][..],
    ] {
        let output = run_zzu(temp.path(), args);
        assert_eq!(
            exit_code_u8(&output),
            EXIT_OK,
            "命令 zzu {} 失败，stderr={}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_ne!(output.stdout, Vec::<u8>::new());
        assert_eq!(
            output.stderr,
            Vec::<u8>::new(),
            "成功命令 zzu {} 不应向 stderr 输出内容",
            args.join(" ")
        );
    }

    // 验证 schema 输出在管道下自动返回紧凑合法 JSON。
    let catalog_out = run_zzu(temp.path(), &["schema"]);
    let catalog: Value = serde_json::from_slice(&catalog_out.stdout).expect("schema catalog JSON");
    assert!(catalog.as_array().is_some_and(|items| items.len() >= 30));

    let detail_out = run_zzu(temp.path(), &["schema", "eas", "timetable"]);
    let detail: Value = serde_json::from_slice(&detail_out.stdout).expect("timetable schema JSON");
    assert_eq!(detail["command"], "eas timetable");
    assert!(detail.get("input").is_some());
    assert!(detail.get("output").is_some());
    assert!(detail.get("errorSchema").is_some());
}

#[test]
fn recharge_amounts_are_validated_before_authentication() {
    let temp = TempDir::new().unwrap();
    for command in [
        &["ecard", "recharge-energy"][..],
        &["ecard", "order", "create"],
    ] {
        let invalid = [command, &["--amount", "0.001", "--dry-run"]].concat();
        let rejected = run_zzu(temp.path(), &invalid);
        assert_eq!(exit_code_u8(&rejected), EXIT_INVALID_INPUT, "{invalid:?}");
        assert_eq!(parse_error_envelope(&rejected).code, "invalid_input");

        let valid = [command, &["--amount", "12.3400", "--dry-run"]].concat();
        let unauthed = run_zzu(temp.path(), &valid);
        assert_eq!(exit_code_u8(&unauthed), EXIT_AUTH_REQUIRED, "{valid:?}");
    }
}

#[test]
fn error_commands_enforce_exit_codes_and_zero_byte_stdout_stream_separation() {
    let temp = TempDir::new().expect("temp dir");

    // 1. 非法标志或未知子命令在参数解析期即返回退出码 2，且 stdout 为 0 字节。
    for bad_args in [
        &["auth", "login", "--password", "leak"][..],
        &["eas", "unknown-subcommand"][..],
    ] {
        let out = run_zzu(temp.path(), bad_args);
        assert_eq!(exit_code_u8(&out), EXIT_INVALID_INPUT);
        let env = parse_error_envelope(&out);
        assert_eq!(env.exit_code, EXIT_INVALID_INPUT);
        assert_eq!(env.code, "invalid_input");
    }

    // 2. 未知 --fields -> 退出码 2（unknown_field）。
    let bad_field = run_zzu(temp.path(), &["auth", "status", "--fields", "typoField"]);
    assert_eq!(exit_code_u8(&bad_field), EXIT_INVALID_INPUT);
    let env = parse_error_envelope(&bad_field);
    assert_eq!(env.code, "unknown_field");

    // 3. 在产生副作用前拦截不支持的 -f ics。
    let ics_out = run_zzu(
        temp.path(),
        &["ecard", "set-room", "1-2--3-301", "-f", "ics"],
    );
    assert_eq!(exit_code_u8(&ics_out), EXIT_INVALID_INPUT);
    let ics_env = parse_error_envelope(&ics_out);
    assert_eq!(ics_env.code, "invalid_input");
    assert!(!temp.path().join("state").exists());

    // 4. 未登录调用业务命令 -> 退出码 3（not_authenticated）。
    let unauth_out = run_zzu(temp.path(), &["eas", "semesters"]);
    assert_eq!(exit_code_u8(&unauth_out), EXIT_AUTH_REQUIRED);
    let unauth_env = parse_error_envelope(&unauth_out);
    assert_eq!(unauth_env.code, "not_authenticated");
    assert!(unauth_env.human_action_required);

    // 5. 未知 schema 命令路径 -> 退出码 7（not_found）。
    let unknown_schema = run_zzu(temp.path(), &["schema", "eas", "unknown"]);
    assert_eq!(exit_code_u8(&unknown_schema), EXIT_NOT_FOUND);
    assert_eq!(parse_error_envelope(&unknown_schema).code, "not_found");
}

fn write_vault(state_dir: &Path, payload: &Value) {
    fs::create_dir(state_dir).unwrap();
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .create_new(true)
        .write(true)
        .open(state_dir.join("vault.json"))
        .unwrap();
    serde_json::to_writer(file, payload).unwrap();
}

#[test]
fn concurrent_processes_preserve_room_changes_and_logouts() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let state = root.join("state");
    let mut payload = json!({"accounts": {}});
    for index in 0..=8 {
        let account = format!("20240000000{index}");
        payload["accounts"][&account] = json!({
            "account": account, "deviceId": "test-device", "tokens": make_future_tokens()
        });
    }
    write_vault(&state, &payload);
    fs::write(
        root.join("config.toml"),
        "default_account = '202400000000'\ntimeout_ms = 9000\n",
    )
    .unwrap();

    let spawn = |account: &str, args: &[&str]| {
        zzu_cmd(root)
            .args(["-a", account])
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut children = vec![spawn(
        "202400000000",
        &["auth", "logout", "--purge", "--yes"],
    )];
    for index in 1..=8 {
        let account = format!("20240000000{index}");
        children.push(spawn(&account, &["ecard", "set-room", "1-2--3-301"]));
        children.push(spawn(&account, &["auth", "logout"]));
    }
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    let saved: Value =
        serde_json::from_slice(&fs::read(state.join("vault.json")).unwrap()).unwrap();
    let accounts = saved["accounts"].as_object().unwrap();
    assert_eq!(accounts.len(), 8);
    assert!(!accounts.contains_key("202400000000"));
    for (account, record) in accounts {
        assert_eq!(record["defaultRoom"], "1-2--3-301", "{account}");
        assert!(record.get("tokens").is_none(), "{account}");
    }
    let config: toml::Value =
        toml::from_str(&fs::read_to_string(root.join("config.toml")).unwrap()).unwrap();
    assert!(config.get("default_account").is_none());
    assert_eq!(config["timeout_ms"].as_integer(), Some(9000));
    assert_private_files(&state, ["vault.json", ".vault.lock"]);
    assert_private_files(root, ["config.toml", ".config.lock"]);
}

fn assert_private_files(dir: &Path, names: [&str; 2]) {
    for name in names {
        assert!(dir.join(name).is_file(), "{name}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for name in names {
            assert_eq!(
                fs::metadata(dir.join(name)).unwrap().permissions().mode() & 0o777,
                0o600,
                "{name}"
            );
        }
    }
    for entry in fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(!name.to_string_lossy().contains(".tmp."), "{name:?}");
    }
}

#[test]
fn cross_process_state_flow_and_permissions() {
    let temp = TempDir::new().expect("temp dir");
    let state_dir = temp.path().join("state");

    fs::write(
        temp.path().join("config.toml"),
        "default_account = \"202400000001\"\n",
    )
    .expect("write config.toml");

    let tokens = make_future_tokens();
    let jwt_marker = tokens.user_token.clone();
    let payload = json!({"defaultAccount":"202400000001","accounts":{"202400000001":{
        "account":"202400000001","deviceId":"test-device","casPassword":"e2e-secret-password","tokens":tokens
    }}});
    write_vault(&state_dir, &payload);

    // 1. 跨进程 auth status：返回完整学号且绝不泄露 JWT 或密码。
    let status_1 = run_zzu(temp.path(), &["auth", "status"]);
    assert_eq!(exit_code_u8(&status_1), EXIT_OK);
    let status_1_text = String::from_utf8_lossy(&status_1.stdout);
    assert!(!status_1_text.contains(&jwt_marker));
    assert!(!status_1_text.contains("e2e-secret-password"));
    let parsed_1: Value = serde_json::from_slice(&status_1.stdout).expect("parse AuthStatusOutput");
    assert_eq!(parsed_1["loggedIn"], true);
    assert_eq!(parsed_1["account"], "202400000001");
    assert_eq!(parsed_1["defaultRoom"], Value::Null);
    assert!(!state_dir.join(".vault.lock").exists());
    assert!(!temp.path().join(".config.lock").exists());

    // 2. 跨进程 ecard set-room 持久化默认房间并保持 Unix 0700/0600 权限与无 .tmp 残留。
    let set_room = run_zzu(temp.path(), &["ecard", "set-room", "1-2--3-301"]);
    assert_eq!(exit_code_u8(&set_room), EXIT_OK);
    let room_out: Value =
        serde_json::from_slice(&set_room.stdout).expect("parse DefaultRoomOutput");
    assert_eq!(room_out["room"], "1-2--3-301");

    assert_private_files(&state_dir, ["vault.json", ".vault.lock"]);

    // 3. 再次跨进程 auth status 确认 defaultRoom 生效；logout 确认门禁与生效。
    let status_2 = run_zzu(temp.path(), &["auth", "status"]);
    assert_eq!(exit_code_u8(&status_2), EXIT_OK);
    let parsed_2: Value =
        serde_json::from_slice(&status_2.stdout).expect("parse AuthStatusOutput 2");
    assert_eq!(parsed_2["defaultRoom"], "1-2--3-301");

    for args in [
        &["auth", "trust", "--revoke", "--dry-run", "--no-input"][..],
        &["auth", "logout", "--dry-run", "--no-input"],
        &["auth", "logout", "--purge", "--dry-run", "--no-input"],
    ] {
        let preview = run_zzu(temp.path(), args);
        assert_eq!(exit_code_u8(&preview), EXIT_OK);
        let receipt: Value = serde_json::from_slice(&preview.stdout).unwrap();
        assert_eq!(receipt["dryRun"], true);
    }
    let blocked = run_zzu(temp.path(), &["auth", "logout", "--purge", "--no-input"]);
    assert_eq!(exit_code_u8(&blocked), EXIT_INVALID_INPUT);
    let error = parse_error_envelope(&blocked);
    assert_eq!(error.code, "confirmation_required");
    assert_eq!(error.next_commands, ["zzu auth logout --purge --dry-run"]);
    let unchanged = run_zzu(temp.path(), &["auth", "status"]);
    assert_eq!(exit_code_u8(&unchanged), EXIT_OK);
    let status: Value = serde_json::from_slice(&unchanged.stdout).unwrap();
    assert_eq!(status["loggedIn"], true);
    let logout_ok = run_zzu(temp.path(), &["auth", "logout", "--no-input"]);
    assert_eq!(exit_code_u8(&logout_ok), EXIT_OK);
    let logout_out: Value =
        serde_json::from_slice(&logout_ok.stdout).expect("parse AuthLogoutOutput");
    assert_eq!(logout_out["dryRun"], false);
    assert_eq!(logout_out["purgedCredentials"], false);

    let status_3 = run_zzu(temp.path(), &["auth", "status"]);
    assert_eq!(exit_code_u8(&status_3), EXIT_OK);
    let parsed_3: Value =
        serde_json::from_slice(&status_3.stdout).expect("parse AuthStatusOutput 3");
    assert_eq!(parsed_3["loggedIn"], false);
    assert_eq!(parsed_3["tokenState"], "missing");
    assert_eq!(parsed_3["hasCasPassword"], true);
    assert_eq!(parsed_3["defaultRoom"], parsed_2["defaultRoom"]);
}

#[cfg(unix)]
#[test]
fn vault_rejects_any_group_or_other_permissions_before_parsing() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new().unwrap();
    let state_dir = temp.path().join("state");
    let path = state_dir.join("vault.json");
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(&path, "invalid json").unwrap();
    for mode in [0o640, 0o602, 0o601] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        let output = run_zzu(temp.path(), &["auth", "status"]);
        assert_eq!(exit_code_u8(&output), 1);
        assert_eq!(parse_error_envelope(&output).code, "vault_error");
        assert!(String::from_utf8_lossy(&output.stderr).contains("chmod 600"));
    }
}

#[test]
fn invalid_config_toml_exits_with_code_2_and_empty_stdout() {
    let temp = TempDir::new().expect("temp dir");
    fs::write(temp.path().join("config.toml"), "unexpected_field = true\n")
        .expect("write bad config.toml");

    let out = run_zzu(temp.path(), &["auth", "status"]);
    assert_eq!(exit_code_u8(&out), EXIT_INVALID_INPUT);
    let env = parse_error_envelope(&out);
    assert_eq!(env.code, "invalid_input");
}

#[test]
fn complete_env_registers_all_shells_and_serves_dynamic_candidates() {
    let temp = TempDir::new().expect("temp dir");
    fs::write(
        temp.path().join("config.toml"),
        "default_account = \"202400001234\"\n",
    )
    .expect("write config.toml");

    // 1. 五种内置 Shell 与 $SHELL 风格路径均可生成合法注册脚本。
    for shell in ["bash", "zsh", "fish", "elvish", "powershell", "/bin/zsh"] {
        let out = zzu_cmd(temp.path())
            .env("COMPLETE", shell)
            .output()
            .expect("run COMPLETE registration");
        assert_eq!(
            exit_code_u8(&out),
            EXIT_OK,
            "COMPLETE={shell} 注册失败，stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stderr, Vec::<u8>::new());
        let script = String::from_utf8(out.stdout).expect("registration script UTF-8");
        assert!(!script.trim().is_empty(), "{shell} 注册脚本不应为空");
        assert!(script.contains("zzu"), "{shell} 注册脚本应包含二进制名 zzu");
    }

    // 2. Zsh 动态回调协议：验证 zzu schema eas <Tab> 与 --fields <Tab> 及 -a <Tab>。
    let schema_cb = zzu_cmd(temp.path())
        .env("COMPLETE", "zsh")
        .env("_CLAP_COMPLETE_INDEX", "3")
        .args(["--", "zzu", "schema", "eas", ""])
        .output()
        .expect("run zsh schema completion callback");
    assert_eq!(exit_code_u8(&schema_cb), EXIT_OK);
    let schema_text = String::from_utf8(schema_cb.stdout).expect("UTF-8 candidates");
    assert!(schema_text.contains("timetable:"));
    assert!(schema_text.contains("classrooms:"));

    let fields_cb = zzu_cmd(temp.path())
        .env("COMPLETE", "zsh")
        .env("_CLAP_COMPLETE_INDEX", "4")
        .args(["--", "zzu", "auth", "status", "--fields", "loggedIn,tok"])
        .output()
        .expect("run zsh fields completion callback");
    assert_eq!(exit_code_u8(&fields_cb), EXIT_OK);
    let fields_text = String::from_utf8(fields_cb.stdout).expect("UTF-8 field candidates");
    assert!(fields_text.starts_with("loggedIn,tokenState:"));

    let account_cb = zzu_cmd(temp.path())
        .env("COMPLETE", "fish")
        .args(["--", "zzu", "--account", ""])
        .output()
        .expect("run fish account completion callback");
    assert_eq!(exit_code_u8(&account_cb), EXIT_OK);
    let account_text = String::from_utf8(account_cb.stdout).expect("UTF-8 account candidates");
    assert!(account_text.contains("202400001234"));
}

#[test]
fn format_flags_override_defaults_and_reject_conflicts_in_any_position() {
    let temp = TempDir::new().unwrap();
    let output = zzu_cmd(temp.path())
        .env("ZZU_FORMAT", "table")
        .args(["schema", "--json"])
        .output()
        .unwrap();
    assert!(
        serde_json::from_slice::<Value>(&output.stdout)
            .unwrap()
            .is_array()
    );
    for args in [
        &["--json", "schema", "--format", "table"][..],
        &["schema", "--json", "--format", "table"],
        &["schema", "--plain", "--json"],
        &["-fjson", "schema", "-f", "table"],
        &["--plain", "schema", "--fields", "command"],
        &["auth", "logout", "--purge", "--dry-run", "-yfics"],
    ] {
        assert_eq!(
            parse_error_envelope(&run_zzu(temp.path(), args)).code,
            "invalid_input"
        );
    }
}

#[test]
fn schema_checks_paths_before_authentication_or_side_effects() {
    let temp = TempDir::new().unwrap();
    let output = run_zzu(
        temp.path(),
        &["--fields", "command", "schema", "--fields", "aliases"],
    );
    let rows: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(rows[0]["command"].is_string() && rows[0]["aliases"].is_array());
    for command in [
        "schema --fields command.bad",
        "--fields invalid schema --fields command",
        "schema --fields output.schema",
        "auth status --fields account.foo",
        "auth logout --purge --yes --fields account.foo",
        "mail messages --fields items.nonExistent",
        "eas classrooms --fields items.nonExistent",
        "eas grades --fields grades.credits.bad",
        "ecard order create --amount 50 --fields amount.bad",
        "net kick --session-id 1 --yes --fields isCurrentMachine.bad",
    ] {
        let args = command.split_whitespace().collect::<Vec<_>>();
        let result = run_zzu(temp.path(), &args);
        assert_eq!(exit_code_u8(&result), 2, "{command}");
        assert_eq!(
            parse_error_envelope(&result).code,
            "unknown_field",
            "{command}"
        );
    }
    let result = zzu_cmd(temp.path())
        .env("ZZU_FORMAT", "table")
        .args(["schema", "auth", "login", "--fields", "input.options.long"])
        .output()
        .unwrap();
    let value: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert!(value["input"]["options"][0]["long"].is_string());
}

#[test]
fn human_catalog_respects_columns_and_plain_ignores_width() {
    let temp = TempDir::new().unwrap();
    for width in [60, 80] {
        let output = zzu_cmd(temp.path())
            .env("COLUMNS", width.to_string())
            .args(["schema", "-f", "table"])
            .output()
            .unwrap();
        let table = String::from_utf8(output.stdout).unwrap();
        assert!(table.contains("eas timetable"));
        assert!(
            table
                .lines()
                .all(|line| unicode_width::UnicodeWidthStr::width(line) <= width)
        );
    }
    let result = zzu_cmd(temp.path())
        .env("COLUMNS", "5")
        .args(["schema", "--plain"])
        .output()
        .unwrap();
    let plain = String::from_utf8(result.stdout).unwrap();
    assert!(plain.starts_with("auth login\t"));
    assert!(plain.lines().all(|line| line.split('\t').count() == 3));
}

#[test]
fn diagnostics_name_missing_commands_and_preserve_clap_suggestions() {
    let temp = TempDir::new().unwrap();
    for (args, expected) in [
        ("eas timtable", "zzu eas timetable"),
        ("mail lis", "zzu mail list"),
        ("eas timetable --tody", "zzu eas timetable --today"),
        ("schema --format jsn", "zzu schema --format json"),
        ("ecard order --json", "zzu ecard order --help"),
    ] {
        let result = run_zzu(temp.path(), &args.split_whitespace().collect::<Vec<_>>());
        let error = parse_error_envelope(&result);
        assert!(
            error.next_commands.iter().any(|item| item == expected),
            "{error:?}"
        );
        assert!(error.remediation.contains(expected));
    }
    let missing = parse_error_envelope(&run_zzu(temp.path(), &[]));
    assert!(missing.message.contains("缺少子命令"));
}
