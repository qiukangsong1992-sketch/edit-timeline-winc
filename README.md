# edit-timeline-codex · Winc

> **升级到 0.1.5 前，请先保存工作并完全退出使用插件的 Codex 客户端。** 新旧版本的进程通信格式不同。市场版 0.1.4 的 MCP 配置可以沿用，0.1.3 和本地测试版用户请按[升级步骤](plugins/timeline/README.md#升级到-015)重新配置。

在终端使用 Codex 时，你可以在 Winc 侧栏按对话回合查看改动。展开一个回合，就能看到当时的提示词和修改过的文件。点击文件名，即可在 Winc 原生 Diff 视图中对比这一回合修改前后的内容。

时间线按日期分组，支持按提示词或文件路径搜索。你可以单独恢复某个文件，也可以恢复整个回合，恢复操作本身也能撤销。

**仅记录 Codex 通过 `apply_patch` 完成的修改。** 手动保存、终端命令或脚本直接写入文件的改动不会单独生成记录。

[使用方法、权限和数据存储](plugins/timeline/README.md) · [安装包](https://github.com/qiukangsong1992-sketch/edit-timeline-winc/releases) · [云端构建](https://github.com/qiukangsong1992-sketch/edit-timeline-winc/actions)

在 Windows x64 或 ARM64 的 Winc 插件市场搜索 `edit-timeline-codex`，或在插件设置中导入 Release 中的 `edit-timeline-winc-0.1.5.zip`。Winc 会下载并校验对应架构的程序。无需安装 Rust 或 Node.js。

需要支持 `mcp_tool` Hook 的本地 Codex。完成配置后，只要 Winc 在运行，就无需每次先打开时间线。全局采集默认关闭，开启后也会记录未在 Winc 打开的项目。完全退出 Winc 后停止采集。

## 本地数据

把 `%USERPROFILE%\AppData\Local\edit-timeline-winc` 粘贴到 Windows 文件资源管理器的地址栏即可打开数据目录。每个项目的提示词和快照保存在 `<项目路径哈希>\history.sqlite` 中，未加密。要删除记录，请打开插件设置，在「清理快照」中选择「清空当前项目」或「清空所有项目」。

## 构建

同一个 Rust 程序提供 Winc 界面和 Codex stdio MCP 两个入口，采集工作由 MCP 进程承担。

Windows 工作流测试并生成正式安装包和两个架构的程序压缩包。正式清单的命令与进程权限均指向 `.winc-bin`，发布时需将工作流生成的清单与对应的程序包一起固定到同一版本。

本地开发可在 Windows 上运行 `cargo test --locked --release -- --test-threads=1` 和 `cargo build --locked --release`。测试使用临时目录，隔离个人 Codex 配置。测试版工作流另外生成自带 `bin` 目录的本地安装包。

独立 Rust 实现，功能参考 [Edit Timeline For Codex](https://github.com/qiukangsong1992-sketch/edit-timeline-for-codex)。采用 [MIT 许可证](plugins/timeline/LICENSE)。
