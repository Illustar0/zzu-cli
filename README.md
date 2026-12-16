# zzu-cli

郑州大学校园服务命令行工具，面向终端用户与 AI Agent，支持统一身份认证、本科教务、校园卡、宿舍电控、校园邮箱与校园网。

命令行帮助见 `zzu help`，机器可读 Schema 见 `zzu schema`，详细操作指南见 [`skills/zzu-cli/SKILL.md`](skills/zzu-cli/SKILL.md)。

## 安装

```sh
# 通过 npm 安装预编译二进制
npm install -g @illustar0/zzu

# 或通过 cargo-binstall 安装预编译二进制
cargo binstall zzu-cli

# 或从源码编译安装
cargo install --locked zzu-cli
```

也可从 [GitHub Releases](https://github.com/Illustar0/zzu-cli/releases) 直接下载对应平台的归档包。

## 构建

构建脚本基于 .NET（见 [`build/Build.cs`](build/Build.cs)）：

```sh
# 格式化检查、Clippy 与测试
dotnet run --project build -- Check

# 编译并打包指定平台的可执行文件（输出至 dist/）
dotnet run --project build -- Package --platform <target>
```

支持的 `<target>` 列表见 [`build/platforms.json`](build/platforms.json)。

## 许可

[GPL-3.0-or-later](LICENSE)
