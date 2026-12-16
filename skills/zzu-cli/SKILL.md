---
name: zzu-cli
description: 使用 zzu 命令操作郑州大学校园服务：查询本科教务课表（含导出 .ics 日历）、成绩单、考试、培养方案与空教室；查询校园卡余额、流水、宿舍电量，充电费与创建收银台充值订单；查看校园邮箱未读数、邮件摘要与网页邮箱链接；管理统一身份认证登录态、多账号、受信任设备与单点登录链接；查看校园网自助服务在线终端并断开指定设备。用户提到郑大、郑州大学、ZZU，或查询上述校园服务时使用。
---

# `zzu` 操作指南

## 命令调用

- 所有命令通过 `npx -y @illustar0/zzu` 执行，无需全局安装。
- 下文使用 `zzu` 作为简写。例如 `zzu schema` 实际执行 `npx -y @illustar0/zzu schema`。
- 非交互调用统一加 `--json --no-input`（避免受用户 `config.toml`、`ZZU_FORMAT` 影响，或仅重定向 `stdout` 时仍在 `stderr` 触发提问）。
- 业务数据写 `stdout`，提示与单行 `CliErrorEnvelope` 写 `stderr`；先检查退出码为 `0` 再解析 `stdout`。
- 如果不确定参数、枚举值或返回字段，可直接运行 `zzu schema` 或 `zzu schema <命令路径>`（如 `zzu schema eas classrooms`）查看 JSON Schema，无需登录。

## 安全与凭据

- `--password-stdin`、`--payment-password-stdin` 与 `--input-json -` 不会被 `--no-input` 拦截，但在未重定向的交互终端上会直接报错。`zzu` 不提供 `--password` 或 `--payment-password`；非交互传密还可配置 `ZZU_PASSWORD_FILE`、`ZZU_NET_PASSWORD_FILE`、`ZZU_PAYMENT_PASSWORD_FILE`。
- 禁止读取 `vault.json`（内含明文密码、JWT 与待支付订单原始载荷）。运行 `zzu auth status --json --no-input` 以检查登录态、令牌有效期（`tokenState` 仅在剩余超过 15 分钟时为 `valid`）、自动重登开关与默认宿舍。
- Unix 下 `vault.json` 权限必须为 `0600`（目录 `0700`）；若组或其他用户有任何权限，命令将拒绝解析并返回退出码 `1`（`vault_error`），请提示用户自行执行 `chmod 600 <path>`。不要删除目录中的 `.vault.lock` 与 `.config.lock`。
- `zzu auth sso`、`zzu mail open`、`zzu ecard order open` 会返回含凭据的 `url`。可按用户要求在当前对话展示，或传给可信 Browser Tool；不要写入持久化日志或发往无关第三方。

## 输出与裁剪

- 格式支持 `-f <table|plain|json|ndjson|md|ics>`（`--json`、`--plain` 为简写）。`plain` 输出无表头 TSV，空列表 0 字节，链接命令仅输出 URL；`ndjson` 仅将顶层数组拆行，分页对象整体占一行。
- 查课表优先加 `--today`、`--tomorrow`、`--date` 或 `--week current`；查大列表优先加 `--fields <点路径>`（如 `--fields items.subject,totalItems`，数组直接写元素字段）。`--fields` 区分大小写，执行前按 Schema 校验，未知字段返回 `2`（`unknown_field`）；未指定格式时自动切为 `json`，与 `table`、`plain`、`md`、`ics` 互斥。
- `-o, --output <PATH>` 仅用于 `eas timetable`（`-` 表示标准输出），写文件时覆盖原文件且不再写 `stdout`。
- `-a, --account <UID>` 切换账号。`--timeout-ms` 限制单次远端 SDK 操作耗时（默认 `15000` 毫秒），全校空教室并发分页共享这一次操作的超时预算。

## 退出码与错误处理

按退出码和 `stderr` 中 `CliErrorEnvelope.code` 分支处理，不要用正则匹配错误文本：

| 退出码 | 典型 `code` | 处理方式 |
| ---: | --- | --- |
| `0` | — | 成功（含 `--dry-run`），解析 `stdout` |
| `1` | `payment_outcome_unknown` | 扣款响应中断、超时、网关未返回明确结果或编解码异常。**严禁重试**，立即运行 `zzu ecard bills --today` 与 `zzu ecard balance` 核账并告知用户 |
| `1` | `remote`、`http`、`decode`、`crypto`、`local_io`、`vault_error` | 汇报 `message` 与 `remediation`。若提示远端操作已完成而本地保存失败，保留脱敏回执告知用户，不要重发请求 |
| `2` | `invalid_input`、`missing_required_input`、`unknown_field`、`confirmation_required` | 用 `zzu schema` 核对参数与字段；`confirmation_required` 见下文确认规则 |
| `3` | `token_expired`（`nextCommands` 含 `zzu auth relogin`） | 已存密码但关闭了自动重登。先告知用户重登可能挤掉手机端官方 App 会话，获准后再运行 `zzu auth relogin` |
| `3` | `not_authenticated`、`invalid_credentials`（或提示 `zzu auth login`） | 本地无可用密码，请用户在交互终端运行 `zzu auth login`（不存密码加 `--no-save-password`，与 `--auto-relogin` 互斥） |
| `4` | `mfa_required`、`invalid_mfa_state`、`mfa_verification_failed` | 请用户在可信设备的交互终端运行 `zzu auth login --trust-device` 完成短信验证 |
| `5` | `timeout`、`connection`、`transport` | 只读或连接超时（`retryable: true`）。检查网络与代理规则，必要时调大 `--timeout-ms` 后有限重试 |
| `7` | `not_found` | 路径、学期、订单或会话不存在，先查对应列表命令（如 `zzu eas semesters`、`zzu net devices`） |

## 常用命令与领域细节

### 认证（`zzu auth`）

```sh
zzu auth status --json --no-input
zzu auth whoami --json --no-input
zzu auth devices --page 1 --page-size 20
zzu auth trust [--device-id <ID>] [--revoke]
zzu auth sso library
zzu auth sso eas --eas-app timetable
zzu auth relogin
zzu auth logout [--purge --yes]
```

- `auth devices` 仅在 `table`、`md` 末列标注「当前设备」，在 `--plain` 第 7 列输出「是」或「否」；`json`、`ndjson` 保留原始分页字段。
- `auth sso <service>` 支持 `email`、`library`、`library_reservation`、`sports_venue_reservation`、`digital_logistics`、`online_service_hall`、`leave`、`president_mailbox`、`ecard`、`eas`。选 `eas` 时必填 `--eas-app`：`student_status`、`program_completion`、`exams`、`academic_warnings`、`grades`、`timetable`、`course_offerings`、`school_calendar`、`available_classrooms`、`classroom_timetable`。

### 本科教务（`zzu eas`）

```sh
zzu eas current-semester --json --no-input
zzu eas semesters --json --no-input
zzu eas timetable --today --json --no-input
zzu eas timetable --week current --json --no-input
zzu eas timetable --full -f ics -o semester.ics --alarm-minutes 15
zzu eas grades [--semester-id <ID>] --json --no-input
zzu eas exams --json --no-input
zzu eas plan [--courses] --json --no-input
zzu eas classroom-catalog --json --no-input
zzu eas classrooms --campus 主校区 --building 北1 --free-units 1-2 --json --no-input
zzu eas classrooms --free-between 08:00-09:40 --fields totalItems --no-input
```

- 日期切片按 `Asia/Shanghai` 计算；日期格式 `YYYY-MM-DD`，时间区间 `HH:MM-HH:MM`，节次区间 `N` 或 `M-N`，带时区时间为 RFC 9557。
- `Timetable.sessions` 仅存 `classId`，需关联 `classes` 取课程详情；切片只过滤 `sessions` 和关联的 `classes`，`units` 保留完整标准作息。
- `eas classrooms` 省略校区和教学楼时会在全校范围内查询；省略 `--page` 时将并发拉取全部页（默认每页 44 条、并发 8），全校查询请配合 `--fields` 或写临时文件聚合。指定 `--page` 并启用 `--free-units` 或 `--free-between` 本地过滤时，`totalItems` 只统计该页过滤后的结果，`page` 与 `totalPages` 均为 `1`，`pageSize` 保留请求值。复杂条件可用 `--input-json '<JSON>|@file|-'`（`camelCase`，未知字段返回 `2`）。
- 日常查空教室优先加 `--campus`、`--building` 或 `--page` 缩小范围；全校全量拉取约需 5 秒，需要跨校区统计或本地多次分析时可写入临时文件复用。

### 校园卡与电控（`zzu ecard`）

```sh
zzu ecard balance --json --no-input
zzu ecard bills --today --json --no-input
zzu ecard bills --days 30 --kind consumption --page 1 --page-size 30 --json --no-input
zzu ecard rooms [--parent <ID>] --json --no-input
zzu ecard set-room 101-102--211-101
zzu ecard energy [--room <ROOM>] --json --no-input
zzu ecard recharge-energy --room <ROOM> --amount 20 --dry-run --json --no-input
zzu ecard order config --json --no-input
zzu ecard order create --amount 50 --json --no-input
zzu ecard order channels --order-id <ID> --json --no-input
zzu ecard order open --order-id <ID> [--channel-id <CID>] --json --no-input
```

- 金额单位为元（`CNY`），`--amount` 须大于 `0` 且去尾零后最多 2 位小数；JSON 金额均为十进制字符串，用 `Decimal` 处理。
- 房间号固定四段 `area-building--level-room`（楼栋与楼层间为双连字符 `--`）。`ecard rooms` 各级返回的 `id` 已是完整累积路径，直接传给下一级 `--parent` 或 `set-room`，不要手工拼接。

### 校园邮箱与校园网（`zzu mail`、`zzu net`）

```sh
zzu mail unread --json --no-input
zzu mail list --page 1 --page-size 20 --json --no-input
zzu mail open --json --no-input
zzu net devices --json --no-input
zzu net kick --session-id <ID> --dry-run --json --no-input
```

- 校园网账密独立于统一身份认证：单独传 `--net-account B` 只读写 `B` 的记录；绑定到身份账号 `A` 需传 `-a A --net-account B`。
- 自助服务默认地址 `http://10.2.7.16:8080/Self` 位于校内私网。开启系统代理或 TUN 时，需将 `*.zzu.edu.cn` 与 `10.0.0.0/8` 设为直连，否则请求超时或 `isCurrentMachine` 失准。

## 写操作确认

`ecard order create`（仅建未支付订单，本地最多缓存 10 笔）、`auth trust [--revoke]` 和不带 `--purge` 的 `auth logout`（仅清令牌）直接执行，也支持 `--dry-run` 预演。

仅以下 3 项操作在非交互执行时必须传 `--yes`（或 `-y`；省略返回 `2`、`confirmation_required`）。用户尚未核对目标时先运行 `--dry-run` 展示核对项，确认后再去掉 `--dry-run` 加 `--yes` 执行；用户已明确核实完整参数时可直接执行：

- `zzu ecard recharge-energy --room <ROOM> --amount <N> --dry-run`：核对 `roomName`、金额、剩余电量、扣款前后余额与 `balanceSufficient`（余额不足时预演仍返回 `0`，`balanceSufficient` 为 `false`）。
- `zzu net kick --session-id <ID> --dry-run`：核对 `ip`、`terminalType` 与 `isCurrentMachine`（为 `true` 会断开本机当前网络）。
- `zzu auth logout --purge --dry-run`：核对 `account`（永久删除目标账号本地保存的全部密码、默认房间与默认账号配置）。
