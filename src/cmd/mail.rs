//! 校园邮箱查询与网页版直连子命令（`zzu mail`）。
//!
//! 支持收件箱未读数统计、分页邮件摘要查询与网页邮箱跳转地址查询。

use zzu::mail::MailMessagePage;

use crate::{
    cli::{MailCommand, MailSubcommand, MailUnreadOutput, PaginationArgs, WebUrlOutput},
    error::CliResult,
    output::{HumanView, build_web_url_table, format_zoned_min},
    session::AppContext,
};

/// 执行 `zzu mail` 领域子命令。
///
/// # Errors
///
/// 未认证、输出格式或字段裁剪无效、分页参数无效或邮箱服务异常时返回对应退出码的 [`crate::error::CliError`]。
pub(crate) async fn run(cmd: &MailCommand, ctx: &mut AppContext<'_>) -> CliResult<()> {
    match &cmd.subcommand {
        MailSubcommand::Unread => run_unread(ctx).await,
        MailSubcommand::List(args) => run_list(args, ctx).await,
        MailSubcommand::Open => run_open(ctx).await,
    }
}

async fn run_unread(ctx: &mut AppContext<'_>) -> CliResult<()> {
    let unread_count = ctx
        .read_mail(async |mail| mail.unread_count().await)
        .await?;
    let output = MailUnreadOutput { unread_count };
    ctx.output.render(&output, build_unread_table)
}

async fn run_list(args: &PaginationArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    super::validate_pagination(Some(args.page), args.page_size)?;
    let page = ctx
        .read_mail(async |mail| mail.messages(args.page, args.page_size).await)
        .await?;
    ctx.output.render(&page, build_messages_table)
}

async fn run_open(ctx: &mut AppContext<'_>) -> CliResult<()> {
    let url = ctx.read_mail(async |mail| mail.webmail_url().await).await?;
    let output = WebUrlOutput {
        target: "webmail".to_owned(),
        url,
    };
    ctx.output.render(&output, build_web_url_table)
}

fn build_unread_table(output: &MailUnreadOutput) -> HumanView {
    HumanView::receipt(
        format!("收件箱未读邮件  {} 封", output.unread_count),
        [output.unread_count.to_string()],
    )
}

fn build_messages_table(page: &MailMessagePage) -> HumanView {
    let mut table = HumanView::new(["状态", "发件人", "主题", "接收时间", "大小"])
        .align_right([4])
        .with_preferred_columns([0, 3, 4])
        .with_footer(format!(
            "第 {}/{} 页（共 {} 封邮件）",
            page.page, page.total_pages, page.total_items
        ))
        .with_empty_message(format!(
            "收件箱第 {}/{} 页暂无邮件（共 {} 封）",
            page.page, page.total_pages, page.total_items
        ));
    for message in &page.items {
        let mut status = String::from(if message.is_read { "已读" } else { "未读" });
        if message.has_attachment {
            status.push_str(" / 附件");
        }
        if message.is_flagged {
            status.push_str(" / 星标");
        }
        let subject = if message.subject.is_empty() {
            "（无主题）"
        } else {
            message.subject.as_str()
        };
        let received = format_zoned_min(&message.received_time);
        table.push_row([
            status,
            format_mail_sender(&message.from).to_owned(),
            subject.to_owned(),
            received,
            format_byte_size(message.size),
        ]);
    }
    table
}

fn format_mail_sender(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some((prefix, rest)) = trimmed.rsplit_once('<')
        && let Some(addr) = rest.strip_suffix('>')
    {
        let display_name = prefix
            .trim()
            .trim_matches(|ch| ch == '"' || ch == '\'')
            .trim();
        if !display_name.is_empty() {
            return display_name;
        }
        let clean_addr = addr.trim();
        if !clean_addr.is_empty() {
            return clean_addr;
        }
    }
    trimmed
}

fn format_byte_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        let whole = bytes / MIB;
        let tenths = (bytes % MIB) * 10 / MIB;
        return format!("{whole}.{tenths} MiB");
    }
    if bytes >= KIB {
        let whole = bytes / KIB;
        let tenths = (bytes % KIB) * 10 / KIB;
        return format!("{whole}.{tenths} KiB");
    }
    format!("{bytes} B")
}

#[cfg(test)]
pub(super) mod tests {
    pub(in crate::cmd) fn seed_contract(harness: &TestHarness) {
        harness.stub.configure(|state| {
            state.mail_messages_result = Some(Ok(sample_mail_page()));
            state.webmail_url_result = Some(Ok("https://example.org/".into()));
        });
    }
    use jiff::ZonedDateTime;
    use zzu::mail::MailMessage;

    use super::*;
    use crate::{
        cli::OutputFormat,
        error::EXIT_INVALID_INPUT,
        session::test_util::{TestHarness, make_test_tokens},
    };

    fn sample_mail_page() -> MailMessagePage {
        let received_time: ZonedDateTime = "2026-11-27T09:30:00+08:00[Asia/Shanghai]"
            .parse()
            .expect("valid zoned time");
        MailMessagePage {
            items: vec![
                MailMessage {
                    id: "2:msg001".to_owned(),
                    from: "教务处 <jwc@zzu.edu.cn>".to_owned(),
                    to: "student@stu.zzu.edu.cn".to_owned(),
                    subject: "关于期末考试安排的通知".to_owned(),
                    summary: Some("请同学们及时核对考场信息".to_owned()),
                    sent_time: Some(received_time.clone()),
                    received_time: received_time.clone(),
                    size: 4096,
                    is_read: false,
                    has_attachment: true,
                    is_flagged: true,
                },
                MailMessage {
                    id: "2:msg002".to_owned(),
                    from: "图书馆 <lib@zzu.edu.cn>".to_owned(),
                    to: "student@stu.zzu.edu.cn".to_owned(),
                    subject: String::new(),
                    summary: None,
                    sent_time: None,
                    received_time,
                    size: 512,
                    is_read: true,
                    has_attachment: false,
                    is_flagged: false,
                },
            ],
            page: 2,
            page_size: 10,
            total_items: 12,
            total_pages: 2,
        }
    }

    #[tokio::test]
    async fn list_rejects_zero_page_or_page_size_before_network() {
        for (page, page_size) in [(0, None), (1, Some(0))] {
            let mut harness = TestHarness::new().with_logged_in_account("202400000001");
            let stub = harness.stub.clone();
            let stdout = harness.stdout.clone();
            let mut ctx = harness.context();

            let cmd = MailCommand {
                subcommand: MailSubcommand::List(PaginationArgs { page, page_size }),
            };
            let err = run(&cmd, &mut ctx)
                .await
                .expect_err("invalid pagination must fail");
            assert_eq!(err.exit_code(), EXIT_INVALID_INPUT);
            assert_eq!(err.code(), crate::error::ErrorCode::InvalidInput);
            assert_eq!(stdout.bytes(), Vec::<u8>::new());
            assert_eq!(
                stub.state().lock().expect("lock stub").mail_messages_calls,
                Vec::new()
            );
        }
    }

    #[tokio::test]
    async fn list_fetches_page_and_renders_json_and_table() {
        let expected_page = sample_mail_page();
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        let stub = harness.stub.clone();
        stub.configure(|state| {
            state.mail_messages_result = Some(Ok(expected_page.clone()));
        });
        let stdout = harness.stdout.clone();
        let mut ctx = harness.context();

        let cmd = MailCommand {
            subcommand: MailSubcommand::List(PaginationArgs {
                page: 2,
                page_size: Some(10),
            }),
        };
        run(&cmd, &mut ctx).await.expect("mail list succeeds");

        let parsed: MailMessagePage =
            serde_json::from_str(stdout.text().trim()).expect("valid MailMessagePage json");
        assert_eq!(parsed, expected_page);
        assert_eq!(
            stub.state().lock().expect("lock stub").mail_messages_calls,
            vec![(2, Some(10))]
        );

        let mut md_harness = TestHarness::new()
            .with_logged_in_account("202400000001")
            .with_format(OutputFormat::Md);
        md_harness.stub.configure(|state| {
            state.mail_messages_result = Some(Ok(expected_page));
        });
        let md_stdout = md_harness.stdout.clone();
        let mut md_ctx = md_harness.context();
        run(&cmd, &mut md_ctx)
            .await
            .expect("markdown mail list succeeds");
        let text = md_stdout.text();
        assert!(text.contains("关于期末考试安排的通知"));
        assert!(text.contains("未读 / 附件 / 星标"));
        assert!(text.contains("（无主题）"));
        assert!(text.contains("4.0 KiB"));
        assert!(text.contains("512 B"));
    }

    #[tokio::test]
    async fn open_returns_the_full_webmail_url_only_on_stdout() {
        let full_url = "https://mail.example.org/main.jsp?sid=example&lang=zh_CN";
        for format in [
            OutputFormat::Json,
            OutputFormat::Ndjson,
            OutputFormat::Table,
            OutputFormat::Md,
        ] {
            let mut harness = TestHarness::new()
                .with_logged_in_account("202400000001")
                .with_format(format);
            harness.stub.configure(|state| {
                state.webmail_url_result = Some(Ok(full_url.to_owned()));
            });
            let stdout = harness.stdout.clone();
            let stderr = harness.stderr.clone();
            let mut ctx = harness.context();

            let cmd = MailCommand {
                subcommand: MailSubcommand::Open,
            };
            run(&cmd, &mut ctx).await.expect("mail open succeeds");

            let rendered = stdout.text();
            assert!(!stderr.text().contains("sid="));
            if matches!(format, OutputFormat::Json | OutputFormat::Ndjson) {
                let output: WebUrlOutput = serde_json::from_str(&rendered).expect("web URL");
                assert_eq!(output.target, "webmail");
                assert_eq!(output.url, full_url);
            } else {
                assert!(rendered.contains("webmail"));
                assert!(rendered.contains(full_url));
            }
        }
    }

    #[tokio::test]
    async fn unread_retries_once_when_open_mail_reports_token_expired() {
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        let fresh_tokens = make_test_tokens(TestHarness::DEFAULT_NOW_EPOCH, 7200, 172_800);
        let stub = harness.stub.clone();
        stub.configure(|state| {
            state.next_login_tokens = Some(fresh_tokens);
            state
                .open_mail_errors
                .push_back(Err(crate::error::CliError::token_expired(
                    "会话刚过期",
                    true,
                )));
            state.unread_count_result = Some(Ok(5));
        });
        let stdout = harness.stdout.clone();
        let mut ctx = harness.context();

        let cmd = MailCommand {
            subcommand: MailSubcommand::Unread,
        };
        run(&cmd, &mut ctx)
            .await
            .expect("retry after token_expired should succeed");

        let parsed: MailUnreadOutput =
            serde_json::from_str(stdout.text().trim()).expect("valid unread json");
        assert_eq!(parsed.unread_count, 5);
        assert_eq!(stub.state().lock().expect("lock stub").reauth_calls, 1);
    }

    #[test]
    fn format_mail_sender_extracts_friendly_display_name_or_falls_back_to_address() {
        assert_eq!(
            format_mail_sender("\"教务处通知\" <jwc@zzu.edu.cn>"),
            "教务处通知"
        );
        assert_eq!(format_mail_sender("教务处 <jwc@zzu.edu.cn>"), "教务处");
        assert_eq!(format_mail_sender("'图书馆' <lib@zzu.edu.cn>"), "图书馆");
        assert_eq!(
            format_mail_sender("\"\" <noreply@zzu.edu.cn>"),
            "noreply@zzu.edu.cn"
        );
        assert_eq!(
            format_mail_sender("<noreply@zzu.edu.cn>"),
            "noreply@zzu.edu.cn"
        );
        assert_eq!(
            format_mail_sender("student@stu.zzu.edu.cn"),
            "student@stu.zzu.edu.cn"
        );
        assert_eq!(
            format_mail_sender("\"ZZU <Admin>\" <admin@zzu.edu.cn>"),
            "ZZU <Admin>"
        );
    }

    #[test]
    fn build_messages_table_omits_internal_ids_and_converts_timestamps_to_shanghai() {
        let mut page = sample_mail_page();
        page.items[0].from = "\"教务处通知\" <jwc@zzu.edu.cn>".to_owned();
        page.items[0].received_time = "2026-11-27T01:30:00Z[UTC]"
            .parse()
            .expect("valid utc zoned");

        let spec = build_messages_table(&page);
        assert_eq!(spec.rows[0][1], "教务处通知");
        assert_eq!(spec.rows[0][3], "2026-11-27 09:30");
        assert_eq!(spec.rows[1][1], "图书馆");
        assert_eq!(spec.rows[1][2], "（无主题）");
        for row in &spec.rows {
            assert!(!row.iter().any(|cell| cell.contains("2:msg")));
        }
    }
}
