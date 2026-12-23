# WOWDL

Rust + GPUI 魔兽世界客户端下载器，复用 cascette-rs 的 NGDP/CASC 安装流水线。

## 启动

在项目根目录运行：

```powershell
cargo run -p wowdl
```

需要 Rust 1.98 或更新版本、Visual Studio C++ Build Tools 和 protoc（原项目依赖）。若固定工具链损坏，可使用已安装的 stable：`cargo +stable run -p wowdl`。

选择客户端、地区、语言和下载目录，再点击开始。程序查询当前官方版本及 Wago 历史 Build 列表；选择版本系列与具体 Build 后，按产品、地区、语言和 BuildConfig 将客户端安装到单独目录。取消不删除已有数据；同一版本再次开始时复用原流水线的断点记录。

当前仅实现 Windows x64 游戏内容下载（正式服、怀旧服、经典旧世）。不包含战网启动器安装、账号登录、并行任务队列或自动更新。历史 Build 使用 Wago 记录的 BuildConfig / CDNConfig，并优先尝试社区历史 CDN 镜像，再回退官方 CDN；不保证历史资源仍完整可用。下载完成不代表已验证游戏可正常启动。

## CDN 线路与测速

下载设置支持自动、官方优先、Archive、Wago 和 Arctium；测速针对已选 Build 的同一 CDN 归档顺序请求每条线路 1 MiB，最多三个官方节点和三个历史镜像。测速时不保存客户端文件，下载进行中不可测速。实测最快线路可应用为优先源，仍保留失败回退。速度仅代表当次样本，不保证整包速度。主归档最多并行四个有界 Range 请求，CASC 写入保持串行。

## GitHub Actions

工作流 `.github/workflows/wowdl-windows.yml` 会在 master/main 分支代码变更、对应 PR、`wowdl-v*` 标签以及手动触发时运行 Windows x64 构建。它使用本地已验证的 Rust 1.100.1 和 protoc 37.0 检查格式、运行下载器及归档线路单测，并构建优化版 `wowdl.exe`，缓存依赖和构建结果。

已完成的运行可在仓库 Actions → WOWDL Windows → Artifacts 下载 `wowdl-windows-x64`，其中包含 EXE、许可证、贡献者说明、使用说明和 SHA-256 校验文件。当默认分支推送包含 WOWDL 软件版本变更或推送匹配 Cargo 版本的 `wowdl-v*` 标签时，测试、编译和校验通过后自动创建对应标签（未存在时）并发布 GitHub Release。普通提交只生成 Actions 构建产物。
