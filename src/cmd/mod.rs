//! 顶层业务子命令路由分发。
//!
//! 按解析后的 [`Commands`] 变体将请求转发至对应的领域实现模块。

pub(crate) mod auth;
pub(crate) mod eas;
pub(crate) mod ecard;
pub(crate) mod mail;
pub(crate) mod net;
pub(crate) mod schema;

use crate::{cli::Commands, error::CliResult, session::AppContext};

pub(super) fn validate_pagination(page: Option<u32>, page_size: Option<u32>) -> CliResult<()> {
    for (name, value) in [("--page", page), ("--page-size", page_size)] {
        if value == Some(0) {
            return Err(crate::error::CliError::invalid_input(
                format!("{name} 必须大于 0"),
                "请传入正整数或省略该参数。",
            ));
        }
    }
    Ok(())
}

/// 将解析后的顶层 [`Commands`] 路由至对应业务领域模块执行。
///
/// # Errors
///
/// 透传具体业务领域子命令返回的 [`crate::error::CliError`]。
pub(crate) async fn dispatch(
    path: &str,
    command: &Commands,
    ctx: &mut AppContext<'_>,
) -> CliResult<()> {
    schema::validate_output(path, command, ctx)?;
    match command {
        Commands::Auth(cmd) => auth::run(cmd, ctx).await,
        Commands::Eas(cmd) => eas::run(cmd, ctx).await,
        Commands::Ecard(cmd) => ecard::run(cmd, ctx).await,
        Commands::Mail(cmd) => mail::run(cmd, ctx).await,
        Commands::Net(cmd) => net::run(cmd, ctx).await,
        Commands::Schema(args) => schema::run(args, ctx),
    }
}
