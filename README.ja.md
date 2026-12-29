<a name="soulsteads-harness"></a>

# Soulsteads Agent Harness

🌐 [English](README.md) · [简体中文](README.zh-CN.md) · [Español](README.es.md) · [Português (Brasil)](README.pt-BR.md) · [日本語](README.ja.md) · [Deutsch](README.de.md) · [Bahasa Indonesia](README.id.md) · [Русский](README.ru.md) · [Français](README.fr.md)

英語版 README が正本です。相違がある場合は英語版を確認してください。この翻訳は製品 UI の多言語対応を意味するものではありません。

<!-- English source: README.md at fb21ebd5fedff4bb2824f17a302a12a426e7bdd8 (blob 973fc01e64c9ba9bc5f31e8041afd6e2d2ce04dc). -->

![Agent Harness — 確認可能なセッションを実行する。](assets/masthead.svg)

**中断したところから作業を再開できるエージェントチームを構築しましょう。**

セルフホスト型の Harness は、役割、モデル、権限を分けてエージェントを実行します。あるエージェントが変更を行い、別のエージェントが独立してレビューするようにできます。タスク履歴を保持し、後で結果を確認して作業を再開できます。まず一つのエージェントから始め、別の視点が必要な作業でチームメンバーを増やしましょう。

v0.3.0 のソースには全画面ターミナル UI が含まれます。[ターミナル UI を試す](docs/START-HERE.md#try-the-full-screen-terminal-ui)

[チームを作る](#build-a-team-with-a2a) · [Harness をインストール](#install-from-source) · [最初のタスクを実行](#run-a-read-only-task) · [Neovim で使用](docs/EDITORS.md) · [すべてのガイド](docs/guide.md)

[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Actions checks](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml/badge.svg?branch=main)](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml)

<a name="what-you-can-do-with-it"></a>

## できること

**小さな変更を別の目で確認してから提供する。** エラーメッセージの改善をリードエージェントに調整させます。編集を作業担当に委任し、その結果を読み取り専用のレビュー担当に渡し、あなたが対応できるよう指摘事項を持ち帰れます。レビュー担当は不足しているテストを探せますが、パッチを書き換えることはできません。

**リリースのチェックリストを明日再開する。** 何が準備済みで、何にまだ対応が必要かをエージェントに確認させます。作業途中でセッションが終了しても、戻って実際に何が実行されたかを確認し、完了した作業と検証が必要な作業を区別できます。

**一つのエージェントから始める。** 変更をどこに加えるべきか尋ねるだけなら、チームの設定は不要です。まず読み取り専用のタスクを試し、必要になった時点で独立した作業担当やレビュー担当を追加しましょう。

<a name="build-a-team-with-a2a"></a>

## A2A でチームを構築

[Agent-to-Agent (A2A)](docs/PROTOCOLS.md#independent-a2a-peers) を使うと、エージェントが別のエージェントにタスクを渡し、後で確認できるタスク ID を取得できます。相手は自身のモデル、指示、ワークスペース、権限で実行されます。受け取るのはあなたが承認した依頼内容であり、リードの会話全体やツールへのアクセス権ではありません。

**これが重要な理由：** 編集担当に書き込み権限を付与し、レビュー担当は読み取り専用にできます。元の引き継ぎが記録されていれば、リードは自分のセッションが再起動した後でも、レビュー担当の状態と指摘事項を取得できます。完了報告はパッチの正しさの証明ではなく、結果が不確かな引き継ぎが黙って再送されることもありません。責任の明確なチームと、一つのモデルが一連の長い会話で全役割を演じる方式との違いです。

[調整担当とレビュー担当を設定](docs/PROTOCOLS.md#independent-a2a-peers) · [組み込みの作業担当グループを試す](docs/DELEGATION.md#fixed-worker-group-with-distinct-review)

<a name="keep-longer-work-on-track"></a>

## 長時間の作業を着実に進める

- **最初からやり直さずに再開する。** プロセスの終了後にセッション記録を開き、実行された内容、完了した内容、確認が必要な内容を確認できます。結果が不明な操作を再実行せず、同じセッションを再開します。
- **重要なコンテキストを保持する。** 対応するセッションでは、元の記録を保持したまま、目標、変更ファイル、検証済みの結果、次の手順をチェックポイントに保存できます。[チェックポイントの仕組み](docs/OPERATIONS.md#context-checkpoints-and-usage)。
- **完了の条件を決める。** オプションの [Workboard 目標ワークフロー](docs/OPERATIONS.md#inspect-a-durable-goal) では、目標が独立したレビューを待つことができます。明示的に再開すると、Harness はエージェントの「完了」という報告を鵜呑みにせず、記録された結果を確認します。

<a name="work-directly-in-your-terminal"></a>

### ターミナルで直接作業

ターミナル UI では各ターンを展開し、どのツールが実行され、完了したかを確認できます。以前のセッションを再び開き、同じ入力欄から続けられます。

**ソースプレビュー。** A2A は現在、同一マシン上の名前付きピアを接続します。ローカルパッチの試行と目標の復旧は別々のワークフローであり、無人でのチーム実行を保証するものではありません。利用前に[テスト済みワークフローと制限](docs/QUALIFICATION.md)を確認してください。

<a name="what-you-can-do"></a>

Harness は [Soulsteads のチーム向けエージェント基盤](https://github.com/soulsteads/soulsteads) におけるエージェントランタイムです。ユーザーが提供するツール対応の OpenAI 互換モデルエンドポイントを使ってセッションを実行します。Workboard は目標とタスクを共有するオプションのレイヤーです。[Agent Home](https://github.com/soulsteads/soulsteads-agent-home) はエージェントの指示とスキルを保持し、[Agent Messaging](https://github.com/soulsteads/soulsteads-agent-messaging) は対応するエージェントをチャットに接続します。どちらも必須ではありません。

<a name="get-started"></a>

## はじめに

<a name="install-harness"></a>

### Harness をインストール

<a name="install-from-source"></a>
<a name="what-you-can-download"></a>

Linux または macOS に最新の公開済み安定版 CLI をインストールします。クローンやソースからのビルドは不要です：

```bash
curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-harness/main/install.sh | bash
```

通常の `~/.soulsteads/bin` にある CLI はインストーラーを再実行して更新でき、設定やセッションは保持されます。既定では最新の安定版を選びます。特定のバージョンを維持するには `bash` の後に `-s -- --version vX.Y.Z` を追加します。ソースからのビルド（`-s -- --source`）や独自のインストール先では、内容の異なる既存実行ファイルを上書きしません。

Homebrew でもインストールできます：

```bash
brew tap soulsteads/tools https://github.com/soulsteads/soulsteads.git
brew install --formula soulsteads/tools/soulsteads-agent-harness
```

必要に応じて表示された PATH コマンドを実行し、`soulsteads-harness --version` を確認します。
[ネイティブパッケージとプラットフォーム要件](docs/native-releases.md) · [ソースからビルド](docs/START-HERE.md#install-from-source)
初期の [v0.1.0 プレリリース](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.1.0) は引き続きソースのみの提供です。

<a name="run-a-read-only-task"></a>

### 読み取り専用タスクを実行

[モデルを接続してワークスペースを選択](docs/START-HERE.md#set-up-your-workspace) し、任意のファイルに対して [読み取り専用タスクを実行](docs/START-HERE.md#run-a-read-only-task) します。設定とセッションは次回の実行まで保持されます。

<a name="inspect-and-recover"></a>

### 確認と復旧

[セッションの手順ガイド](docs/START-HERE.md#inspect-and-recover) を使ってセッションを探し、何を実行したか確認して続けます。長時間の作業については [永続的な目標を確認する方法](docs/OPERATIONS.md#inspect-a-durable-goal) を参照してください。

### Neovim

Neovim で Harness を利用するには [CodeCompanion の設定](docs/EDITORS.md) に従ってください。

<a name="guides"></a>

<a name="operator-guides"></a>

## オペレーターガイド

[すべてのガイド](docs/guide.md) · [ツール、承認、復旧](docs/OPERATIONS.md) · [プレビューの制限とテスト済みワークフロー](docs/QUALIFICATION.md) · [読み取り専用の実行状態エクスポート](docs/LIFECYCLE.md)

<a name="license"></a>

## ライセンス

[Apache-2.0](LICENSE)

<!-- Soulsteads project concept and direction: Scott Glover (scottgl@gmail.com). -->
