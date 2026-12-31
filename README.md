# edit-timeline-codex · Winc

> **Windows MCP 测试版**　从旧版升级后，请在时间线中启用 MCP，重启 Codex，核对 `/mcp` 和 `/hooks`。仅使用 MCP 工具 Hook，保留原数据目录和项目范围。开启全局采集后包括未在 Winc 打开的项目。此分支只用于测试。

在终端使用 Codex 时，你可以在 Winc 侧栏按对话回合查看改动。展开一个回合，就能看到当时的提示词和修改过的文件。点击文件名，即可在 Winc 原生 Diff 视图中对比这一回合修改前后的内容。

时间线按日期分组，支持按提示词或文件路径搜索。你可以单独恢复某个文件，也可以恢复整个回合，恢复操作本身也能撤销。

**仅记录 Codex 通过 `apply_patch` 完成的修改。** 手动保存、终端命令或脚本直接写入文件的改动不会单独生成记录。

[使用方法、权限和数据存储](plugins/timeline/README.md) · [安装包](https://github.com/qiukangsong1992-sketch/edit-timeline-winc/releases) · [云端构建](https://github.com/qiukangsong1992-sketch/edit-timeline-winc/actions)

在 Winc 的插件设置中添加对应架构的测试 ZIP。程序已内置，无需单独安装 Rust 或 Node.js。

## 本地数据

把 `%USERPROFILE%\AppData\Local\edit-timeline-winc` 粘贴到 Windows 文件资源管理器的地址栏即可打开数据目录。每个项目的提示词和快照保存在 `<项目路径哈希>\history.sqlite` 中，未加密。要删除记录，请打开插件设置，在「清理快照」中选择「清空当前项目」或「清空所有项目」。

## 构建

同一个 Rust 程序负责 Winc 界面、Codex stdio MCP 和按需启动的采集器。

Windows 工作流测试并生成 x64 和 ARM64 两份自包含测试 ZIP。

本地开发可在 Windows 上运行 cargo test 和 cargo build --release，将可执行文件放入 plugins/timeline/bin，加载开发插件。测试使用临时目录，隔离个人 Codex 配置。

独立 Rust 实现，功能参考 [Edit Timeline For Codex](https://github.com/qiukangsong1992-sketch/edit-timeline-for-codex)。采用 [MIT 许可证](plugins/timeline/LICENSE)。
