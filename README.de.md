<a name="soulsteads-harness"></a>

# Soulsteads Agent Harness

🌐 [English](README.md) · [简体中文](README.zh-CN.md) · [Español](README.es.md) · [Português (Brasil)](README.pt-BR.md) · [日本語](README.ja.md) · [Deutsch](README.de.md) · [Bahasa Indonesia](README.id.md) · [Русский](README.ru.md) · [Français](README.fr.md)

Die englische README ist die maßgebliche Fassung. Bei Abweichungen gilt das Original. Diese Übersetzung bedeutet nicht, dass die Produktoberfläche lokalisiert ist.

<!-- English source: README.md at fb21ebd5fedff4bb2824f17a302a12a426e7bdd8 (blob 973fc01e64c9ba9bc5f31e8041afd6e2d2ce04dc). -->

![Agent Harness – Sitzungen ausführen, die sich überprüfen lassen.](assets/masthead.svg)

**Stellen Sie ein Agententeam zusammen, das seine Arbeit dort fortsetzen kann, wo es aufgehört hat.**

Der selbst gehostete Harness führt Agenten mit getrennten Rollen, Modellen und Berechtigungen aus. Lassen Sie einen Agenten eine Änderung vornehmen und einen zweiten diese unabhängig prüfen. Bewahren Sie den Aufgabenverlauf auf, damit Sie Ergebnisse überprüfen und später weiterarbeiten können. Beginnen Sie mit einem Agenten und ergänzen Sie das Team, sobald eine Aufgabe einen zweiten Blick erfordert.

Der Quellcode von v0.3.0 enthält eine Vollbild-Terminaloberfläche. [Terminaloberfläche ausprobieren](docs/START-HERE.md#try-the-full-screen-terminal-ui)

[Ein Team aufbauen](#build-a-team-with-a2a) · [Harness installieren](#install-from-source) · [Erste Aufgabe ausführen](#run-a-read-only-task) · [In Neovim nutzen](docs/EDITORS.md) · [Alle Anleitungen](docs/guide.md)

[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Actions checks](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml/badge.svg?branch=main)](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml)

<a name="what-you-can-do-with-it"></a>

## Was Sie damit tun können

**Eine kleine Änderung mit einer zweiten Prüfung ausliefern.** Bitten Sie einen koordinierenden Agenten, eine verständlichere Fehlermeldung zu organisieren. Er kann die Bearbeitung an einen ausführenden Agenten delegieren, das Ergebnis einem Prüfer mit Lesezugriff übergeben und dessen Feststellungen zurückbringen, damit Sie darauf reagieren können. Der Prüfer kann einen fehlenden Test finden, ohne den Patch umschreiben zu können.

**Morgen eine Release-Checkliste fortsetzen.** Bitten Sie den Agenten zu prüfen, was bereit ist und was noch Aufmerksamkeit braucht. Endet die Sitzung mitten in der Aufgabe, können Sie später nachsehen, was tatsächlich ausgeführt wurde, und abgeschlossene von noch zu überprüfenden Arbeiten unterscheiden.

**Mit einem Agenten beginnen.** Nur um zu fragen, wohin eine Änderung gehört, müssen Sie kein Team einrichten. Probieren Sie zunächst eine Aufgabe mit reinem Lesezugriff aus und ergänzen Sie bei Bedarf einen separaten ausführenden oder prüfenden Agenten.

<a name="build-a-team-with-a2a"></a>

## Ein Team mit A2A aufbauen

[Agent-to-Agent (A2A)](docs/PROTOCOLS.md#independent-a2a-peers) ermöglicht einem Agenten, eine Aufgabe an einen anderen zu übergeben und eine später abfragbare Aufgaben-ID zurückzuerhalten. Der andere Agent läuft mit seinem eigenen Modell, seinen eigenen Anweisungen, Arbeitsbereich und Berechtigungen. Er erhält die von Ihnen genehmigte Aufgabenbeschreibung, nicht die gesamte Unterhaltung des Koordinators oder dessen Werkzeugzugriff.

**Warum das wichtig ist:** Sie können dem bearbeitenden Agenten Schreibzugriff erteilen und dem Prüfer nur Lesezugriff lassen. Der Koordinator kann Status und Feststellungen des Prüfers auch nach einem Neustart seiner eigenen Sitzung abrufen, sofern die ursprüngliche Übergabe aufgezeichnet wurde. Eine Abschlussmeldung beweist nicht, dass der Patch korrekt ist, und eine unklare Übergabe wird nicht stillschweigend erneut gesendet. Das unterscheidet ein Team mit klaren Verantwortlichkeiten von einem langen Chat, in dem ein einzelnes Modell alle Rollen übernimmt.

[Koordinator und Prüfer einrichten](docs/PROTOCOLS.md#independent-a2a-peers) · [Integrierte Gruppe ausführender Agenten ausprobieren](docs/DELEGATION.md#fixed-worker-group-with-distinct-review)

<a name="keep-longer-work-on-track"></a>

## Längere Arbeiten auf Kurs halten

- **Fortsetzen, ohne von vorn zu beginnen.** Öffnen Sie nach Prozessende den Sitzungsverlauf, um zu sehen, was ausgeführt und abgeschlossen wurde und was überprüft werden muss. Setzen Sie dieselbe Sitzung fort, statt eine Aktion mit unbekanntem Ergebnis zu wiederholen.
- **Wichtigen Kontext bewahren.** Unterstützte Sitzungen können Ziel, geänderte Dateien, verifizierte Ergebnisse und nächsten Schritt als Checkpoint speichern, während der ursprüngliche Verlauf erhalten bleibt. [So funktionieren Checkpoints](docs/OPERATIONS.md#context-checkpoints-and-usage).
- **Festlegen, was als abgeschlossen gilt.** Im optionalen [Workboard-Zielworkflow](docs/OPERATIONS.md#inspect-a-durable-goal) kann ein Ziel auf unabhängige Prüfung warten. Beim ausdrücklichen Fortsetzen prüft Harness das aufgezeichnete Ergebnis, statt die Abschlussmeldung eines Agenten ungeprüft zu akzeptieren.

<a name="work-directly-in-your-terminal"></a>

### Direkt im Terminal arbeiten

Klappen Sie in der Terminaloberfläche einzelne Gesprächsrunden auf, um zu sehen, welche Werkzeuge ausgeführt wurden und ob sie fertig sind. Öffnen Sie eine frühere Sitzung erneut und arbeiten Sie im selben Eingabefeld weiter.

**Quellcode-Vorschau.** A2A verbindet derzeit benannte Peers auf demselben Rechner. Der lokale Patch-Probelauf und die Zielwiederherstellung sind getrennte Workflows, keine Zusage einer unbeaufsichtigten Teamausführung. Prüfen Sie die [getesteten Workflows und Grenzen](docs/QUALIFICATION.md), bevor Sie sich darauf verlassen.

<a name="what-you-can-do"></a>

Harness ist die Agentenlaufzeit der [Soulsteads-Infrastruktur für Agententeams](https://github.com/soulsteads/soulsteads). Es führt Sitzungen über einen von Ihnen bereitgestellten, werkzeugfähigen und OpenAI-kompatiblen Modellendpunkt aus; Workboard ist eine optionale gemeinsame Ziel- und Aufgabenebene. [Agent Home](https://github.com/soulsteads/soulsteads-agent-home) bewahrt Anweisungen und Fähigkeiten eines Agenten; [Agent Messaging](https://github.com/soulsteads/soulsteads-agent-messaging) bringt einen unterstützten Agenten in den Chat. Keines von beiden ist erforderlich.

<a name="get-started"></a>

## Erste Schritte

<a name="install-harness"></a>

### Harness installieren

<a name="install-from-source"></a>
<a name="what-you-can-download"></a>

Installieren Sie die neueste stabile veröffentlichte CLI unter Linux oder macOS. Klonen oder Kompilieren des Quellcodes ist nicht nötig:

```bash
curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-harness/main/install.sh | bash
```

Starten Sie den Installer erneut, um die CLI im normalen Pfad `~/.soulsteads/bin` zu aktualisieren; Einstellungen und Sitzungen bleiben erhalten. Standardmäßig wird die neueste stabile Version gewählt. Mit `-s -- --version vX.Y.Z` nach `bash` bleiben Sie bei einer konkreten Version. Quellcode-Builds (`-s -- --source`) und benutzerdefinierte Installationspfade überschreiben keine abweichenden ausführbaren Dateien.

Alternativ Installation mit Homebrew:

```bash
brew tap soulsteads/tools https://github.com/soulsteads/soulsteads.git
brew install --formula soulsteads/tools/soulsteads-agent-harness
```

Führen Sie bei Bedarf den angezeigten PATH-Befehl aus und prüfen Sie anschließend `soulsteads-harness --version`.
[Native Pakete und Plattformanforderungen](docs/native-releases.md) · [Aus dem Quellcode erstellen](docs/START-HERE.md#install-from-source)
Die ursprüngliche [Vorabversion v0.1.0](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.1.0) bleibt ausschließlich als Quellcode verfügbar.

<a name="run-a-read-only-task"></a>

### Eine Aufgabe mit reinem Lesezugriff ausführen

[Modell verbinden und Arbeitsbereich auswählen](docs/START-HERE.md#set-up-your-workspace), dann [eine Aufgabe mit reinem Lesezugriff ausführen](docs/START-HERE.md#run-a-read-only-task) und dazu eine beliebige Datei wählen. Ihre Konfiguration und Sitzung bleiben für den nächsten Lauf erhalten.

<a name="inspect-and-recover"></a>

### Überprüfen und wiederherstellen

Nutzen Sie die [Sitzungsanleitung](docs/START-HERE.md#inspect-and-recover), um die Sitzung zu finden, ihre Aktionen zu prüfen und sie fortzusetzen. Für längere Arbeiten siehe [dauerhafte Ziele überprüfen](docs/OPERATIONS.md#inspect-a-durable-goal).

### Neovim

Folgen Sie der [CodeCompanion-Einrichtung](docs/EDITORS.md), um Harness in Neovim zu nutzen.

<a name="guides"></a>

<a name="operator-guides"></a>

## Anleitungen für Betreiber

[Alle Anleitungen](docs/guide.md) · [Werkzeuge, Genehmigungen und Wiederherstellung](docs/OPERATIONS.md) · [Vorschaugrenzen und getestete Workflows](docs/QUALIFICATION.md) · [Nur lesender Export des Ausführungsstatus](docs/LIFECYCLE.md)

<a name="license"></a>

## Lizenz

[Apache-2.0](LICENSE)

<!-- Soulsteads project concept and direction: Scott Glover (scottgl@gmail.com). -->
