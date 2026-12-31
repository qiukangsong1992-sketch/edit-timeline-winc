# edit-timeline-codex · Winc

> **Windows 按需采集测试版。** 配置并信任 Hook 后，在 Winc 运行期间，Codex 的内置终端、外部终端和桌面端本地会话都可以触发记录，无需先打开时间线。全局采集会涵盖未在 Winc 中打开的项目。仅浏览代码不会启动采集器，完全退出 Winc 后停止采集。

在终端使用 Codex 时，你可以在 Winc 侧栏按对话回合查看改动。展开一个回合，就能看到当时的提示词和修改过的文件。点击文件名，即可在 Winc 原生 Diff 视图中对比这一回合修改前后的内容。

时间线按日期分组，支持按提示词或文件路径搜索。你可以单独恢复某个文件，也可以恢复整个回合，恢复操作本身也能撤销。

**仅记录 Codex 通过 `apply_patch` 完成的修改。** 手动保存、终端命令或脚本直接写入文件的改动不会单独生成记录。

[使用方法、权限和数据存储](plugins/timeline/README.md) · [安装包](https://github.com/qiukangsong1992-sketch/edit-timeline-winc/releases) · [云端构建](https://github.com/qiukangsong1992-sketch/edit-timeline-winc/actions)

在 Winc 插件市场搜索 `edit-timeline-codex`，安装后点击左侧栏顶部的图层图标。也可以从 Release 下载 `edit-timeline-winc-版本.zip`，在设置的插件页面选择添加 ZIP。安装时 Winc 会联网下载并校验对应架构的程序，无需安装 Rust。

## 本地数据

把 `%USERPROFILE%\AppData\Local\edit-timeline-winc` 粘贴到 Windows 文件资源管理器的地址栏即可打开数据目录。每个项目的提示词和快照保存在 `<项目路径哈希>\history.sqlite` 中，未加密。要删除记录，请打开插件设置，在「清理快照」中选择「清空当前项目」或「清空所有项目」。

## 构建

这是一个 Windows 原生代码插件。Rust 进程通过 JSON-RPC 与 Winc 通信，通过本机命名管道接收 Codex Hook 事件，只读取补丁指定的文件。

在 GitHub Actions 运行 Windows 工作流。该流程使用 Windows Server 2022 运行测试，为 x64 和 ARM64 构建 Rust 可执行文件，计算包大小与 SHA-256，并由 Winc 校验和打包。下载 windows 产物，将两个 timeline-windows-*.zip 上传到清单指定的 Release，提交生成的 plugin.json，再用固定提交向 Winc Registry 提交收录申请。

本地开发可在 Windows 上运行 cargo test 和 cargo build --release，将可执行文件放入 plugins/timeline/.winc-bin，加载开发插件。测试使用临时目录，隔离个人 Codex 配置。

独立 Rust 实现，功能参考 [Edit Timeline For Codex](https://github.com/qiukangsong1992-sketch/edit-timeline-for-codex)。采用 [MIT 许可证](plugins/timeline/LICENSE)。
