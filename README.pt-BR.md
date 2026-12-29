<a name="soulsteads-harness"></a>

# Soulsteads Agent Harness

🌐 [English](README.md) · [简体中文](README.zh-CN.md) · [Español](README.es.md) · [Português (Brasil)](README.pt-BR.md) · [日本語](README.ja.md) · [Deutsch](README.de.md) · [Bahasa Indonesia](README.id.md) · [Русский](README.ru.md) · [Français](README.fr.md)

O README em inglês é a referência canônica; em caso de divergência, consulte o original. Esta tradução não implica que a interface do produto esteja localizada.

<!-- English source: README.md at fb21ebd5fedff4bb2824f17a302a12a426e7bdd8 (blob 973fc01e64c9ba9bc5f31e8041afd6e2d2ce04dc). -->

![Agent Harness: execute uma sessão que você possa inspecionar.](assets/masthead.svg)

**Monte uma equipe de agentes capaz de retomar o trabalho de onde parou.**

O Harness, hospedado por você, executa agentes com funções, modelos e permissões separados. Deixe um agente fazer uma alteração e outro revisá-la de forma independente; mantenha o histórico das tarefas para inspecionar os resultados e retomar o trabalho depois. Comece com um único agente e adicione colegas quando uma tarefa precisar de outra perspectiva.

O código-fonte da v0.3.0 inclui uma interface de terminal em tela cheia. [Experimente a interface de terminal](docs/START-HERE.md#try-the-full-screen-terminal-ui)

[Monte uma equipe](#build-a-team-with-a2a) · [Instale o Harness](#install-from-source) · [Execute sua primeira tarefa](#run-a-read-only-task) · [Use no Neovim](docs/EDITORS.md) · [Todos os guias](docs/guide.md)

[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Actions checks](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml/badge.svg?branch=main)](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml)

<a name="what-you-can-do-with-it"></a>

## O que você pode fazer

**Entregue uma pequena alteração com uma segunda revisão.** Peça a um agente coordenador que organize a melhoria de uma mensagem de erro. Ele pode delegar a edição a um executor, enviar o resultado a um revisor somente leitura e trazer as descobertas para você decidir como agir. O revisor pode identificar um teste ausente sem conseguir reescrever o patch.

**Retome amanhã uma lista de verificação de lançamento.** Peça ao agente para verificar o que está pronto e o que ainda precisa de atenção. Se a sessão terminar no meio da tarefa, você poderá voltar para ver o que realmente foi executado e distinguir o trabalho concluído do que ainda precisa verificar.

**Comece com um único agente.** Não é necessário configurar uma equipe só para perguntar onde uma alteração deve ser feita. Experimente primeiro uma tarefa somente leitura e adicione um executor ou revisor separado quando o trabalho justificar.

<a name="build-a-team-with-a2a"></a>

## Monte uma equipe com A2A

[Agent-to-Agent (A2A)](docs/PROTOCOLS.md#independent-a2a-peers) permite que um agente delegue uma tarefa a outro e receba um ID de tarefa para consultar posteriormente. O outro agente executa com seu próprio modelo, instruções, espaço de trabalho e permissões. Ele recebe a descrição que você aprovar, não toda a conversa do coordenador nem acesso às ferramentas dele.

**Por que isso importa:** Você pode conceder acesso de escrita ao agente editor e manter o revisor em modo somente leitura. O coordenador consegue obter o estado e as descobertas do revisor mesmo após reiniciar a própria sessão, desde que a delegação original tenha sido registrada. Um relato de conclusão não comprova que o patch está correto, e uma delegação incerta não é reenviada silenciosamente. Essa é a diferença entre uma equipe com responsabilidades claras e uma longa conversa em que um modelo desempenha todos os papéis.

[Configure um coordenador e um revisor](docs/PROTOCOLS.md#independent-a2a-peers) · [Experimente um grupo integrado de executores](docs/DELEGATION.md#fixed-worker-group-with-distinct-review)

<a name="keep-longer-work-on-track"></a>

## Mantenha trabalhos longos no rumo certo

- **Retome sem começar do zero.** Quando um processo terminar, abra o registro da sessão para ver o que foi executado, o que foi concluído e o que precisa ser verificado. Retome a mesma sessão em vez de repetir uma ação cujo resultado é desconhecido.
- **Preserve o contexto importante.** Sessões compatíveis podem criar checkpoints do objetivo, dos arquivos alterados, dos resultados verificados e do próximo passo, preservando o registro original. [Veja como os checkpoints funcionam](docs/OPERATIONS.md#context-checkpoints-and-usage).
- **Decida o que significa concluir.** No [fluxo de objetivos do Workboard](docs/OPERATIONS.md#inspect-a-durable-goal) opcional, um objetivo pode aguardar revisão independente. Ao retomar explicitamente, o Harness verifica o resultado registrado em vez de aceitar sem confirmação que um agente disse ter concluído.

<a name="work-directly-in-your-terminal"></a>

### Trabalhe diretamente no seu terminal

Na interface de terminal, expanda cada interação para ver quais ferramentas foram executadas e se terminaram. Reabra uma sessão anterior e continue no mesmo campo de composição.

**Prévia do código-fonte.** Atualmente, A2A conecta pares identificados por nome na mesma máquina. O teste de patch local e a recuperação de objetivos são fluxos independentes, não uma promessa de execução da equipe sem supervisão. Consulte os [fluxos testados e seus limites](docs/QUALIFICATION.md) antes de depender deles.

<a name="what-you-can-do"></a>

Harness é o ambiente de execução de agentes da [infraestrutura de equipes de agentes Soulsteads](https://github.com/soulsteads/soulsteads). Ele executa sessões usando um endpoint de modelo compatível com OpenAI e capaz de usar ferramentas que você fornece; Workboard é uma camada opcional de objetivos e tarefas compartilhados. [Agent Home](https://github.com/soulsteads/soulsteads-agent-home) mantém as instruções e habilidades de um agente; [Agent Messaging](https://github.com/soulsteads/soulsteads-agent-messaging) leva um agente compatível ao chat. Nenhum deles é obrigatório.

<a name="get-started"></a>

## Primeiros passos

<a name="install-harness"></a>

### Instale o Harness

<a name="install-from-source"></a>
<a name="what-you-can-download"></a>

Instale a versão estável mais recente da CLI publicada no Linux ou macOS. Não é necessário clonar nem compilar o código-fonte:

```bash
curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-harness/main/install.sh | bash
```

Execute o instalador novamente para atualizar a CLI no local padrão `~/.soulsteads/bin`; suas configurações e sessões são preservadas. A versão estável mais recente é escolhida por padrão. Acrescente `-s -- --version vX.Y.Z` após `bash` para manter uma versão específica. Compilações a partir do código-fonte (`-s -- --source`) e destinos personalizados não sobrescrevem executáveis diferentes.

Ou instale via Homebrew:

```bash
brew tap soulsteads/tools https://github.com/soulsteads/soulsteads.git
brew install --formula soulsteads/tools/soulsteads-agent-harness
```

Execute o comando PATH exibido, se necessário, e verifique `soulsteads-harness --version`.
[Pacotes nativos e requisitos de plataforma](docs/native-releases.md) · [Compile a partir do código-fonte](docs/START-HERE.md#install-from-source)
A [versão preliminar v0.1.0](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.1.0) original continua disponível apenas como código-fonte.

<a name="run-a-read-only-task"></a>

### Execute uma tarefa somente leitura

[Conecte seu modelo e escolha seu espaço de trabalho](docs/START-HERE.md#set-up-your-workspace); em seguida, [execute uma tarefa somente leitura](docs/START-HERE.md#run-a-read-only-task) em um arquivo à sua escolha. Sua configuração e sessão são mantidas para a próxima execução.

<a name="inspect-and-recover"></a>

### Inspecione e recupere

Use o [passo a passo da sessão](docs/START-HERE.md#inspect-and-recover) para localizar a sessão, ver o que ela fez e continuá-la. Para trabalhos mais longos, veja [como inspecionar um objetivo persistente](docs/OPERATIONS.md#inspect-a-durable-goal).

### Neovim

Siga a [configuração do CodeCompanion](docs/EDITORS.md) para usar o Harness no Neovim.

<a name="guides"></a>

<a name="operator-guides"></a>

## Guias para operadores

[Todos os guias](docs/guide.md) · [Ferramentas, aprovações e recuperação](docs/OPERATIONS.md) · [Limites da prévia e fluxos testados](docs/QUALIFICATION.md) · [Exportação do estado de execução somente leitura](docs/LIFECYCLE.md)

<a name="license"></a>

## Licença

[Apache-2.0](LICENSE)

<!-- Soulsteads project concept and direction: Scott Glover (scottgl@gmail.com). -->
