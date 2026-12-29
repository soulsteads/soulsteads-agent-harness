<a name="soulsteads-harness"></a>

# Soulsteads Agent Harness

🌐 [English](README.md) · [简体中文](README.zh-CN.md) · [Español](README.es.md) · [Português (Brasil)](README.pt-BR.md) · [日本語](README.ja.md) · [Deutsch](README.de.md) · [Bahasa Indonesia](README.id.md) · [Русский](README.ru.md) · [Français](README.fr.md)

Le README anglais fait foi ; en cas de divergence, consultez l’original. Cette traduction n’implique pas une localisation de l’interface du produit.

<!-- English source: README.md at fb21ebd5fedff4bb2824f17a302a12a426e7bdd8 (blob 973fc01e64c9ba9bc5f31e8041afd6e2d2ce04dc). -->

![Agent Harness – Exécutez une session que vous pouvez inspecter.](assets/masthead.svg)

**Constituez une équipe d’agents capable de reprendre là où elle s’est arrêtée.**

Harness, auto-hébergé, exécute des agents aux rôles, modèles et permissions distincts. Laissez un agent effectuer une modification et un autre l’examiner indépendamment ; conservez l’historique des tâches pour inspecter les résultats et reprendre le travail plus tard. Commencez avec un seul agent, puis ajoutez des coéquipiers lorsqu’une tâche nécessite un autre regard.

Le code source de la v0.3.0 comprend une interface de terminal plein écran. [Essayer l’interface de terminal](docs/START-HERE.md#try-the-full-screen-terminal-ui)

[Constituer une équipe](#build-a-team-with-a2a) · [Installer Harness](#install-from-source) · [Exécuter votre première tâche](#run-a-read-only-task) · [Utiliser dans Neovim](docs/EDITORS.md) · [Tous les guides](docs/guide.md)

[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Actions checks](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml/badge.svg?branch=main)](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml)

<a name="what-you-can-do-with-it"></a>

## Ce que vous pouvez faire

**Livrer une petite modification avec un deuxième regard.** Demandez à un agent coordinateur d’organiser l’amélioration d’un message d’erreur. Il peut déléguer la modification à un exécutant, transmettre le résultat à un réviseur en lecture seule, puis vous rapporter les constats sur lesquels agir. Le réviseur peut repérer un test manquant sans pouvoir réécrire le correctif.

**Reprendre demain une liste de vérification de publication.** Demandez à l’agent de vérifier ce qui est prêt et ce qui nécessite encore de l’attention. Si la session se termine au milieu d’une tâche, vous pourrez revenir voir ce qui a réellement été exécuté et distinguer le travail terminé de celui qui reste à vérifier.

**Commencer avec un seul agent.** Il n’est pas nécessaire de configurer une équipe simplement pour demander où effectuer une modification. Essayez d’abord une tâche en lecture seule, puis ajoutez un exécutant ou un réviseur distinct lorsque le travail le justifie.

<a name="build-a-team-with-a2a"></a>

## Constituer une équipe avec A2A

[Agent-to-Agent (A2A)](docs/PROTOCOLS.md#independent-a2a-peers) permet à un agent de confier une tâche à un autre et de recevoir un identifiant de tâche consultable ultérieurement. L’autre agent utilise son propre modèle, ses instructions, son espace de travail et ses permissions. Il reçoit la description de tâche que vous approuvez, pas toute la conversation du coordinateur ni son accès aux outils.

**Pourquoi c’est important :** Vous pouvez accorder un accès en écriture à un agent chargé des modifications et conserver un réviseur en lecture seule. Le coordinateur peut récupérer l’état et les constats du réviseur même après le redémarrage de sa propre session, à condition que la délégation initiale ait été enregistrée. Un rapport d’achèvement ne prouve pas que le correctif est correct, et une délégation incertaine n’est pas renvoyée silencieusement. C’est la différence entre une équipe aux responsabilités claires et une longue conversation où un modèle joue tous les rôles.

[Configurer un coordinateur et un réviseur](docs/PROTOCOLS.md#independent-a2a-peers) · [Essayer un groupe d’exécutants intégré](docs/DELEGATION.md#fixed-worker-group-with-distinct-review)

<a name="keep-longer-work-on-track"></a>

## Garder le cap sur les travaux de longue durée

- **Reprendre sans recommencer.** Après la fin d’un processus, ouvrez le journal de session pour voir ce qui a été exécuté, ce qui est terminé et ce qui doit être vérifié. Reprenez la même session plutôt que de répéter une action dont l’issue est inconnue.
- **Conserver le contexte important.** Les sessions compatibles peuvent enregistrer des points de contrôle pour l’objectif, les fichiers modifiés, les résultats vérifiés et l’étape suivante tout en conservant le journal original. [Comprendre les points de contrôle](docs/OPERATIONS.md#context-checkpoints-and-usage).
- **Décider de ce qui constitue l’achèvement.** Dans le [flux d’objectifs Workboard](docs/OPERATIONS.md#inspect-a-durable-goal) facultatif, un objectif peut attendre une revue indépendante. Lors d’une reprise explicite, Harness vérifie le résultat enregistré au lieu d’accepter sans confirmation l’annonce d’achèvement d’un agent.

<a name="work-directly-in-your-terminal"></a>

### Travailler directement dans votre terminal

Dans l’interface de terminal, développez les tours de conversation pour voir quels outils se sont exécutés et s’ils ont terminé. Rouvrez une session précédente et poursuivez depuis le même champ de saisie.

**Aperçu du code source.** A2A relie actuellement des pairs nommés sur une même machine. L’essai du correctif local et la récupération des objectifs sont des flux distincts, et non une promesse d’exécution d’équipe sans surveillance. Consultez les [flux testés et leurs limites](docs/QUALIFICATION.md) avant de vous y fier.

<a name="what-you-can-do"></a>

Harness est l’environnement d’exécution des agents de [l’infrastructure Soulsteads pour équipes d’agents](https://github.com/soulsteads/soulsteads). Il exécute des sessions via un point d’accès à un modèle compatible OpenAI capable d’utiliser des outils que vous fournissez ; Workboard est une couche facultative d’objectifs et tâches partagés. [Agent Home](https://github.com/soulsteads/soulsteads-agent-home) conserve les instructions et compétences de l’agent ; [Agent Messaging](https://github.com/soulsteads/soulsteads-agent-messaging) intègre un agent compatible à la messagerie. Aucun des deux n’est obligatoire.

<a name="get-started"></a>

## Premiers pas

<a name="install-harness"></a>

### Installer Harness

<a name="install-from-source"></a>
<a name="what-you-can-download"></a>

Installez la dernière version stable publiée de l’interface en ligne de commande sur Linux ou macOS. Aucun clonage ni compilation des sources n’est nécessaire :

```bash
curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-harness/main/install.sh | bash
```

Relancez l’installateur pour mettre à jour la CLI dans `~/.soulsteads/bin` ; vos réglages et sessions sont conservés. La dernière version stable est sélectionnée par défaut. Ajoutez `-s -- --version vX.Y.Z` après `bash` pour conserver une version précise. Les compilations depuis les sources (`-s -- --source`) et les emplacements personnalisés n’écrasent pas les exécutables différents.

Vous pouvez aussi l’installer avec Homebrew :

```bash
brew tap soulsteads/tools https://github.com/soulsteads/soulsteads.git
brew install --formula soulsteads/tools/soulsteads-agent-harness
```

Exécutez la commande PATH affichée si nécessaire, puis vérifiez `soulsteads-harness --version`.
[Paquets natifs et prérequis des plateformes](docs/native-releases.md) · [Compiler depuis le code source](docs/START-HERE.md#install-from-source)
La [préversion v0.1.0](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.1.0) initiale reste distribuée uniquement sous forme de code source.

<a name="run-a-read-only-task"></a>

### Exécuter une tâche en lecture seule

[Connectez votre modèle et choisissez votre espace de travail](docs/START-HERE.md#set-up-your-workspace), puis [exécutez une tâche en lecture seule](docs/START-HERE.md#run-a-read-only-task) sur un fichier de votre choix. Votre configuration et votre session sont conservées pour la prochaine exécution.

<a name="inspect-and-recover"></a>

### Inspecter et récupérer

Suivez le [parcours de la session](docs/START-HERE.md#inspect-and-recover) pour retrouver une session, inspecter ce qu’elle a fait et la poursuivre. Pour les travaux plus longs, consultez [comment inspecter un objectif durable](docs/OPERATIONS.md#inspect-a-durable-goal).

### Neovim

Suivez la [configuration de CodeCompanion](docs/EDITORS.md) pour utiliser Harness dans Neovim.

<a name="guides"></a>

<a name="operator-guides"></a>

## Guides opérateur

[Tous les guides](docs/guide.md) · [Outils, approbations et récupération](docs/OPERATIONS.md) · [Limites de l’aperçu et flux testés](docs/QUALIFICATION.md) · [Export d’état d’exécution en lecture seule](docs/LIFECYCLE.md)

<a name="license"></a>

## Licence

[Apache-2.0](LICENSE)

<!-- Soulsteads project concept and direction: Scott Glover (scottgl@gmail.com). -->
