<a name="soulsteads-harness"></a>

# Soulsteads Agent Harness

🌐 [English](README.md) · [简体中文](README.zh-CN.md) · [Español](README.es.md) · [Português (Brasil)](README.pt-BR.md) · [日本語](README.ja.md) · [Deutsch](README.de.md) · [Bahasa Indonesia](README.id.md) · [Русский](README.ru.md) · [Français](README.fr.md)

本译文以英文 README 为准；如有差异，请参阅英文原文。产品界面语言支持情况不因本译文而改变。

<!-- English source: README.md at fb21ebd5fedff4bb2824f17a302a12a426e7bdd8 (blob 973fc01e64c9ba9bc5f31e8041afd6e2d2ce04dc). -->

![Agent Harness — 运行可供检查的会话。](assets/masthead.svg)

**组建一支能够接续工作的智能体团队。**

自托管的 Harness 以独立的角色、模型和权限运行智能体。让一个智能体进行修改，另一个独立审查；保留任务历史，以便检查结果并在以后继续工作。从单个智能体开始，当任务需要另一双眼睛时再增加队友。

v0.3.0 源代码包含全屏终端界面。[试用终端界面](docs/START-HERE.md#try-the-full-screen-terminal-ui)

[组建团队](#build-a-team-with-a2a) · [安装 Harness](#install-from-source) · [运行第一项任务](#run-a-read-only-task) · [在 Neovim 中使用](docs/EDITORS.md) · [全部指南](docs/guide.md)

[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Actions checks](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml/badge.svg?branch=main)](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml)

<a name="what-you-can-do-with-it"></a>

## 可以用它做什么

**让小改动得到第二次审查后再交付。** 请协调智能体组织改进一条错误消息。它可以将编辑交给执行智能体，把结果发送给只读审查者，并带回审查发现供你处理。审查者可以寻找遗漏的测试，但不能重写补丁。

**明天继续处理发布检查清单。** 请智能体检查哪些项目已就绪，哪些仍需关注。如果会话在任务中途结束，你可以回来查看实际执行了什么，区分已完成的工作与仍需核实的工作。

**从一个智能体开始。** 仅仅询问某项修改应该放在哪里，不需要先组建团队。先尝试一项只读任务，然后在工作确有需要时增加独立的执行者或审查者。

<a name="build-a-team-with-a2a"></a>

## 使用 A2A 组建团队

[Agent-to-Agent (A2A)](docs/PROTOCOLS.md#independent-a2a-peers) 允许一个智能体把任务交给另一个智能体，并取得可在稍后查询的任务 ID。另一个智能体使用自己的模型、指令、工作区和权限运行。它收到的是你批准的任务说明，而不是协调者的整个对话或工具访问权限。

**为什么这很重要：** 你可以给编辑智能体授予写入权限，同时让审查者保持只读。如果原始任务交接已记录，即使协调者自己的会话重启，它也能获取审查者的状态和发现。报告任务完成并不能证明补丁正确，结果不确定的交接也不会被静默重发。这就是职责明确的团队与由同一模型在漫长对话中扮演所有角色之间的区别。

[设置协调者和审查者](docs/PROTOCOLS.md#independent-a2a-peers) · [尝试内置的执行者组](docs/DELEGATION.md#fixed-worker-group-with-distinct-review)

<a name="keep-longer-work-on-track"></a>

## 让长时间任务保持在正轨上

- **无需从头开始即可恢复。** 进程退出后，打开会话记录，查看执行了什么、完成了什么以及哪些事项需要核实。恢复同一个会话，而不要重放结果未知的操作。
- **保留重要上下文。** 受支持的会话可以为目标、已修改文件、已验证结果和下一步建立检查点，同时保留原始记录。[了解检查点如何工作](docs/OPERATIONS.md#context-checkpoints-and-usage)。
- **决定何时算作完成。** 在可选的 [Workboard 目标工作流](docs/OPERATIONS.md#inspect-a-durable-goal) 中，目标可以等待独立审查。明确恢复时，Harness 会检查已记录的结果，而不是直接相信智能体说的“完成”。

<a name="work-directly-in-your-terminal"></a>

### 直接在终端中工作

在终端界面中展开各轮交互，查看哪些工具运行过以及是否完成。重新打开之前的会话，并从同一个输入区继续。

**源代码预览。** A2A 目前连接同一台机器上有名称的对等智能体。本地补丁试验与目标恢复是独立的工作流，并不保证团队能够无人值守地执行任务。依赖这些功能之前，请查看[已测试的工作流与限制](docs/QUALIFICATION.md)。

<a name="what-you-can-do"></a>

Harness 是 [Soulsteads 团队智能体基础设施](https://github.com/soulsteads/soulsteads) 中的智能体运行时。它使用你提供的、支持工具调用且兼容 OpenAI 的模型端点运行会话；Workboard 是可选的共享目标与任务层。[Agent Home](https://github.com/soulsteads/soulsteads-agent-home) 保存智能体的指令与技能；[Agent Messaging](https://github.com/soulsteads/soulsteads-agent-messaging) 将受支持的智能体接入聊天。两者均非必需。

<a name="get-started"></a>

## 开始使用

<a name="install-harness"></a>

### 安装 Harness

<a name="install-from-source"></a>
<a name="what-you-can-download"></a>

在 Linux 或 macOS 上安装最新的已发布稳定版 CLI。无需克隆或编译源码：

```bash
curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-harness/main/install.sh | bash
```

重新运行安装程序即可更新标准位置 `~/.soulsteads/bin` 中的 CLI，保留设置和会话。默认选择最新稳定版；若要保留指定版本，请在 `bash` 后添加 `-s -- --version vX.Y.Z`。从源码构建（`-s -- --source`）或安装到自定义目录时，仍不会覆盖内容不同的现有可执行文件。

也可以使用 Homebrew 安装：

```bash
brew tap soulsteads/tools https://github.com/soulsteads/soulsteads.git
brew install --formula soulsteads/tools/soulsteads-agent-harness
```

如有需要，执行打印出的 PATH 命令，然后检查 `soulsteads-harness --version`。
[原生软件包及平台要求](docs/native-releases.md) · [从源码构建](docs/START-HERE.md#install-from-source)
最初的 [v0.1.0 预发布版本](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.1.0) 仍然仅提供源码。

<a name="run-a-read-only-task"></a>

### 运行一项只读任务

[连接模型并选择工作区](docs/START-HERE.md#set-up-your-workspace)，然后对你选择的文件[运行一项只读任务](docs/START-HERE.md#run-a-read-only-task)。配置及会话会被保留，以供下次运行使用。

<a name="inspect-and-recover"></a>

### 检查与恢复

使用[会话操作指南](docs/START-HERE.md#inspect-and-recover) 查找会话、查看它执行的操作并继续工作。对于较长的工作，请参考[如何检查持久目标](docs/OPERATIONS.md#inspect-a-durable-goal)。

### Neovim

按照 [CodeCompanion 设置指南](docs/EDITORS.md) 在 Neovim 中使用 Harness。

<a name="guides"></a>

<a name="operator-guides"></a>

## 操作员指南

[全部指南](docs/guide.md) · [工具、审批与恢复](docs/OPERATIONS.md) · [预览限制和已测试的工作流](docs/QUALIFICATION.md) · [只读运行状态导出](docs/LIFECYCLE.md)

<a name="license"></a>

## 许可证

[Apache-2.0](LICENSE)

<!-- Soulsteads project concept and direction: Scott Glover (scottgl@gmail.com). -->
