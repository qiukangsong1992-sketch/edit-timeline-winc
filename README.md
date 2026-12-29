# Edit Timeline for Codex · Winc

Windows 原生代码插件。Rust 进程通过 JSON-RPC 在 Winc 侧栏中显示每回合的提示词与文件，支持原生差异、置顶、搜索、恢复和撤销恢复。

[使用方法、权限和数据存储](plugins/timeline/README.md) · [安装包](https://github.com/qiukangsong1992-sketch/edit-timeline-winc/releases) · [云端构建](https://github.com/qiukangsong1992-sketch/edit-timeline-winc/actions)

市场收录后，在支持社区代码插件的 Winc 版本搜索 Edit Timeline for Codex。Winc 0.4.0 可从 Release 下载 edit-timeline-winc-版本.zip，在设置的插件页面选择添加 ZIP。安装时联网校验并下载对应架构的程序，用户无需安装 Rust。

## 构建

在 GitHub Actions 运行 Windows 工作流。该流程使用 Windows Server 2022 运行测试，为 x64 和 ARM64 构建 Rust 可执行文件，计算包大小与 SHA-256，并由 Winc 校验和打包。下载 windows 产物，将两个 timeline-windows-*.zip 上传到清单指定的 Release，提交生成的 plugin.json，再用固定提交向 Winc Registry 提交收录申请。

本地开发可在 Windows 上运行 cargo test 和 cargo build --release，将可执行文件放入 plugins/timeline/.winc-bin，加载开发插件。测试使用临时目录，隔离个人 Codex 配置。

独立 Rust 实现，功能参考 [Edit Timeline For Codex](https://github.com/qiukangsong1992-sketch/edit-timeline-for-codex)。采用 [MIT 许可证](plugins/timeline/LICENSE)。
