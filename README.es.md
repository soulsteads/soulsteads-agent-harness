<a name="soulsteads-harness"></a>

# Soulsteads Agent Harness

🌐 [English](README.md) · [简体中文](README.zh-CN.md) · [Español](README.es.md) · [Português (Brasil)](README.pt-BR.md) · [日本語](README.ja.md) · [Deutsch](README.de.md) · [Bahasa Indonesia](README.id.md) · [Русский](README.ru.md) · [Français](README.fr.md)

El README en inglés es la referencia canónica; si hay discrepancias, consulta el original. Esta traducción no implica que la interfaz del producto esté localizada.

<!-- English source: README.md at fb21ebd5fedff4bb2824f17a302a12a426e7bdd8 (blob 973fc01e64c9ba9bc5f31e8041afd6e2d2ce04dc). -->

![Agent Harness: ejecuta una sesión que puedas inspeccionar.](assets/masthead.svg)

**Crea un equipo de agentes capaz de retomar el trabajo donde lo dejó.**

Harness, con alojamiento propio, ejecuta agentes con roles, modelos y permisos separados. Deja que un agente haga un cambio y otro lo revise de forma independiente; conserva el historial de sus tareas para inspeccionar los resultados y retomar el trabajo más adelante. Empieza con un solo agente y añade compañeros cuando una tarea requiera otra perspectiva.

El código fuente de v0.3.0 incluye una interfaz de terminal a pantalla completa. [Prueba la interfaz de terminal](docs/START-HERE.md#try-the-full-screen-terminal-ui)

[Crea un equipo](#build-a-team-with-a2a) · [Instala Harness](#install-from-source) · [Ejecuta tu primera tarea](#run-a-read-only-task) · [Úsalo en Neovim](docs/EDITORS.md) · [Todas las guías](docs/guide.md)

[![License: Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)
[![GitHub Actions checks](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml/badge.svg?branch=main)](https://github.com/soulsteads/soulsteads-agent-harness/actions/workflows/linux-amd64.yml)

<a name="what-you-can-do-with-it"></a>

## Qué puedes hacer con Harness

**Entrega un cambio pequeño con una segunda revisión.** Pide a un agente coordinador que organice la mejora de un mensaje de error. Puede delegar la edición a un ejecutor, enviar el resultado a un revisor de solo lectura y devolverte los hallazgos para que decidas cómo actuar. El revisor puede detectar una prueba faltante sin poder reescribir el parche.

**Retoma mañana una lista de verificación de una versión.** Pide al agente que compruebe qué está listo y qué aún requiere atención. Si la sesión termina a mitad de una tarea, podrás volver para ver qué se ejecutó realmente y distinguir lo terminado de lo que todavía debes verificar.

**Empieza con un solo agente.** No necesitas configurar un equipo para preguntar dónde corresponde un cambio. Prueba primero una tarea de solo lectura; después añade un ejecutor o revisor independiente cuando el trabajo lo justifique.

<a name="build-a-team-with-a2a"></a>

## Crea un equipo con A2A

[Agent-to-Agent (A2A)](docs/PROTOCOLS.md#independent-a2a-peers) permite que un agente delegue una tarea a otro y reciba un ID de tarea que pueda consultar más adelante. El otro agente se ejecuta con su propio modelo, instrucciones, espacio de trabajo y permisos. Recibe las instrucciones que tú apruebes, no toda la conversación del coordinador ni acceso a sus herramientas.

**Por qué importa:** Puedes dar acceso de escritura a un agente editor y mantener al revisor en modo de solo lectura. El coordinador puede recuperar el estado y los hallazgos del revisor incluso tras reiniciar su propia sesión, siempre que se haya registrado la delegación original. Un informe de finalización no demuestra que el parche sea correcto, y una delegación incierta no se reenvía silenciosamente. Esa es la diferencia entre un equipo con responsabilidades claras y una larga conversación en la que un modelo representa todos los papeles.

[Configura un coordinador y un revisor](docs/PROTOCOLS.md#independent-a2a-peers) · [Prueba un grupo de ejecutores integrado](docs/DELEGATION.md#fixed-worker-group-with-distinct-review)

<a name="keep-longer-work-on-track"></a>

## Mantén el rumbo en trabajos prolongados

- **Reanuda sin empezar de cero.** Cuando un proceso termine, abre el registro de sesión para ver qué se ejecutó, qué terminó y qué requiere comprobación. Reanuda la misma sesión en lugar de repetir una acción de resultado desconocido.
- **Conserva el contexto importante.** Las sesiones compatibles pueden guardar puntos de control del objetivo, los archivos modificados, los resultados verificados y el siguiente paso conservando el registro original. [Consulta cómo funcionan los puntos de control](docs/OPERATIONS.md#context-checkpoints-and-usage).
- **Decide qué significa terminar.** En el [flujo de objetivos de Workboard](docs/OPERATIONS.md#inspect-a-durable-goal) opcional, un objetivo puede quedar a la espera de revisión independiente. Al reanudar explícitamente, Harness verifica el resultado registrado en lugar de aceptar sin más que un agente diga que ha terminado.

<a name="work-directly-in-your-terminal"></a>

### Trabaja directamente en tu terminal

En la interfaz de terminal, expande cada turno para ver qué herramientas se ejecutaron y si terminaron. Vuelve a abrir una sesión anterior y continúa desde el mismo campo de composición.

**Vista previa del código fuente.** A2A conecta actualmente pares identificados por nombre en la misma máquina. La prueba de parche local y la recuperación de objetivos son flujos independientes, no una promesa de ejecución del equipo sin supervisión. Consulta los [flujos probados y sus límites](docs/QUALIFICATION.md) antes de confiar en ellos.

<a name="what-you-can-do"></a>

Harness es el entorno de ejecución de agentes de la [infraestructura de equipos de agentes Soulsteads](https://github.com/soulsteads/soulsteads). Ejecuta sesiones mediante un endpoint de modelo compatible con OpenAI y con capacidad de usar herramientas que tú proporciones; Workboard es una capa opcional de objetivos y tareas compartidos. [Agent Home](https://github.com/soulsteads/soulsteads-agent-home) conserva las instrucciones y habilidades del agente; [Agent Messaging](https://github.com/soulsteads/soulsteads-agent-messaging) incorpora un agente compatible al chat. Ninguno es obligatorio.

<a name="get-started"></a>

## Primeros pasos

<a name="install-harness"></a>

### Instala Harness

<a name="install-from-source"></a>
<a name="what-you-can-download"></a>

Instala la CLI estable publicada más reciente en Linux o macOS. No necesitas clonar ni compilar el código fuente:

```bash
curl -fsSL https://raw.githubusercontent.com/soulsteads/soulsteads-agent-harness/main/install.sh | bash
```

Vuelve a ejecutar el instalador para actualizar la CLI en la ruta habitual `~/.soulsteads/bin`; la configuración y las sesiones se conservan. Por defecto se elige la última versión estable. Añade `-s -- --version vX.Y.Z` después de `bash` para mantener una versión exacta. Las compilaciones desde el código fuente (`-s -- --source`) y las rutas personalizadas no sobrescriben ejecutables diferentes.

También puedes instalarla mediante Homebrew:

```bash
brew tap soulsteads/tools https://github.com/soulsteads/soulsteads.git
brew install --formula soulsteads/tools/soulsteads-agent-harness
```

Ejecuta el comando PATH mostrado, si es necesario, y comprueba `soulsteads-harness --version`.
[Paquetes nativos y requisitos de plataforma](docs/native-releases.md) · [Compila desde el código fuente](docs/START-HERE.md#install-from-source)
La [versión preliminar v0.1.0](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.1.0) original sigue disponible únicamente como código fuente.

<a name="run-a-read-only-task"></a>

### Ejecuta una tarea de solo lectura

[Conecta tu modelo y elige tu espacio de trabajo](docs/START-HERE.md#set-up-your-workspace); luego [ejecuta una tarea de solo lectura](docs/START-HERE.md#run-a-read-only-task) sobre un archivo que elijas. Tu configuración y sesión se conservan para la siguiente ejecución.

<a name="inspect-and-recover"></a>

### Inspecciona y recupera

Usa el [recorrido de sesión](docs/START-HERE.md#inspect-and-recover) para localizar la sesión, ver qué hizo y continuarla. Para trabajos prolongados, consulta [cómo inspeccionar un objetivo persistente](docs/OPERATIONS.md#inspect-a-durable-goal).

### Neovim

Sigue la [configuración de CodeCompanion](docs/EDITORS.md) para usar Harness en Neovim.

<a name="guides"></a>

<a name="operator-guides"></a>

## Guías del operador

[Todas las guías](docs/guide.md) · [Herramientas, aprobaciones y recuperación](docs/OPERATIONS.md) · [Límites de la vista previa y flujos probados](docs/QUALIFICATION.md) · [Exportación de estado de ejecución de solo lectura](docs/LIFECYCLE.md)

<a name="license"></a>

## Licencia

[Apache-2.0](LICENSE)

<!-- Soulsteads project concept and direction: Scott Glover (scottgl@gmail.com). -->
