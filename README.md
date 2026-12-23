# WOWDL · 魔兽世界客户端下载器

当前版本：**v0.1.0（开发测试版）**。

[![Windows 构建](https://github.com/wolone/wowdl/actions/workflows/wowdl-windows.yml/badge.svg)](https://github.com/wolone/wowdl/actions/workflows/wowdl-windows.yml)
[![Rust](https://img.shields.io/badge/Rust-1.98%2B-orange.svg)](https://www.rust-lang.org/)
[![许可证](https://img.shields.io/badge/许可证-MIT%20%2F%20Apache--2.0-blue.svg)](#许可证)

WOWDL 是一款基于 **Rust + GPUI** 开发的 Windows 魔兽世界客户端下载工具。它采用战网风格的中文桌面界面，通过 cascette-rs 提供的 NGDP/CASC 安装引擎，从官方 CDN 或可用的社区镜像下载游戏数据，无需安装战网启动器。

## 功能特性

- **客户端选择**：支持正式服、进度服和经典旧世。
- **版本选择**：支持当前官方版本，以及从 Wago 获取的历史版本和具体 Build。
- **地区及语言**：支持中国、美国、欧洲、韩国、台湾地区，以及简体中文、繁体中文、英语、韩语和德语。
- **CDN 线路管理**：自动选择、官方优先、Archive、Wago、Arctium，保留其他可用线路作为失败回退。
- **线路测速**：以所选版本的同一 CDN 归档为样本，每条线路读取 1 MiB，可比较速度并选择最快线路。测速不保存游戏文件。
- **并行下载**：归档最多四路 Range 请求并发，CASC 数据串行写入。
- **下载监控**：显示下载进度、实际传输速度、预计剩余时间，支持停止下载及同版本重新开始时的断点续传。
- **版本更新检测**：左下角显示软件版本和有爱论坛链接，启动时自动查询 GitHub Releases，也可手动检查，发现新版可点击进入发布页面。

## 下载与使用

目前提供 Windows x64 构建。

1. 打开 [GitHub Releases](https://github.com/wolone/wowdl/releases)，选择所需的 WOWDL 版本。
2. 在版本的 Assets 中下载 `wowdl-v版本号-windows-x64.zip`；开发构建仍可在 [GitHub Actions](https://github.com/wolone/wowdl/actions/workflows/wowdl-windows.yml) 的 Artifacts 下载。
3. 解压后运行 `wowdl.exe`。
4. 选择客户端类型、地区、语言、目标目录和游戏版本。
5. 可先进行 CDN 测速，选定线路后点击开始下载。

发布 ZIP 包含程序、许可证、使用说明及 SHA-256 校验文件。Actions 构建产物保留 30 天，Release 供用户长期下载。

> 历史版本的下载取决于对应 BuildConfig、CDNConfig 和归档数据是否仍然可用。部分历史版本可能已不完整；下载完成也不代表服务器仍可登录或游戏一定能够启动。

## 从源码构建

### 环境要求

- Windows x64。
- Rust 1.98 或更高版本，CI 使用已验证的 Rust 1.100.1。
- Visual Studio C++ Build Tools（MSVC 和 Windows SDK）。
- Protocol Buffers 编译器 `protoc`，CI 使用 37.0。
- Git。

在 PowerShell 中执行：

```powershell
git clone https://github.com/wolone/wowdl.git
cd wowdl
rustup toolchain install 1.100.1 --component rustfmt
cargo +1.100.1 run --locked -p wowdl
```

生成优化后的可执行文件：

```powershell
cargo +1.100.1 build --release --locked -p wowdl --bin wowdl
```

构建产物位于 `target/release/wowdl.exe`。首次编译需要下载和编译 Rust、GPUI 等依赖，耗时会相对较长。

## 项目结构

| 模块 | 主要职责 |
| --- | --- |
| `crates/wowdl` | GPUI 桌面界面、客户端及版本选择、CDN 测速、下载控制 |
| `crates/cascette-installation` | 产品信息解析、下载安装、归档范围请求与断点续传 |
| `crates/cascette-protocol` | TACT、Ribbit、CDN 协议及网络通信 |
| `crates/cascette-client-storage` | 本地 CASC 存储、归档与索引 |
| `crates/cascette-formats` | NGDP/CASC 二进制格式解析 |
| `crates/cascette-crypto` | 哈希、加密及密钥处理 |
| `crates/cascette-import` | Wago 等社区数据源导入 |
| `.github/workflows/wowdl-windows.yml` | Windows 自动检查、测试、构建和打包 |

其他 cascette-rs 模块仍保留在工作区，以支持底层协议、存储和相关工具。

## 开发与持续集成

Windows 工作流支持 master/main 分支相关代码推送、Pull Request、`wowdl-v*` 标签和手动触发。构建流程包括格式检查、WOWDL 单元测试、归档 Range 测试及 Release 优化打包。普通代码提交只上传 Artifact；当默认分支（master）中的 `crates/wowdl/Cargo.toml` 软件版本发生变化时，通过测试、编译和校验后自动创建标签 `wowdl-v版本号` 并发布 GitHub Release（0.x 与预发布版本标记为预发行），无需手动创建标签。发布说明自动收录自上一 WOWDL 标签以来的完整 Git 提交记录，首发额外包含中文功能清单。

也可手动发布已提交的当前版本（例如首次发布 v0.1.0）：

```powershell
git tag -a wowdl-v0.1.0 -m "WOWDL v0.1.0"
git push origin wowdl-v0.1.0
```

提交格式采用英文 Conventional Commits 前缀和中文描述，例如：

```text
feat: 添加历史版本选择功能
fix: 修复 CDN 下载失败回退逻辑
docs: 更新中文使用说明
ci: 优化 Windows 构建流程
```

- [下载器详细说明](crates/wowdl/README.md)
- [贡献指南](CONTRIBUTING.md)
- [贡献者名单](CONTRIBUTORS.md)
- [上游更新记录](CHANGELOG.md)

## 当前阶段与限制

WOWDL 已实现 Windows 客户端实际下载，目前仍处于开发阶段。暂不包含战网登录、账号管理、通用游戏启动器、自更新功能，也不保证支持所有历史 Build 或所有现代 Blizzard 存储后端。

欢迎通过 [Issues](https://github.com/wolone/wowdl/issues) 反馈问题。提交下载问题时，建议附上客户端类型、地区、Build、所用 CDN 线路及错误信息。

## 致谢

本项目基于开源项目 [cascette-rs](https://github.com/wowemulation-dev/cascette-rs) 开发，继承其对 Blizzard NGDP 内容分发与 CASC 本地存储系统的 Rust 实现。

感谢原项目作者及贡献者、[Wago Tools](https://wago.tools/) 和 WoW 开源社区维护的版本与 CDN 数据。

如需了解上游项目的详细功能和技术文档，请访问 [cascette-rs](https://github.com/wowemulation-dev/cascette-rs)。也欢迎支持[原项目作者](https://github.com/sponsors/danielsreichenbach)。

## 许可证

本项目延续上游双许可证模式，可任选其一：

- [MIT](LICENSE-MIT)
- [Apache 2.0](LICENSE-APACHE)

除非明确另有声明，提交到本项目的贡献也采用相同的双许可证。

WOWDL 是独立的第三方开源工具，与 Blizzard Entertainment（暴雪娱乐）及 Battle.net（战网）无官方关联。魔兽世界及相关商标、游戏资源归各自权利人所有。本项目不包含游戏资源，请遵守相关使用条款及适用法律。
