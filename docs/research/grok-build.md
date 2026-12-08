# Grok Build: arquitectura, seguridad y lecciones para CodeMyCode

## Alcance reproducible

El analisis se fijo en el repositorio oficial `xai-org/grok-build`, commit [`a881e6703f46b01d8c7d4a5437683546df30449d`](https://github.com/xai-org/grok-build/commit/a881e6703f46b01d8c7d4a5437683546df30449d), observado el 20 de julio de 2026. El archivo [`SOURCE_REV`](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/SOURCE_REV) declara `c5c4ce03436b4bb2cec43d3feaa27dee0109bf37` como revision del monorepo de origen. Los paquetes principales declaran la version 0.2.106.

Es una exportacion periodica de un monorepo interno, no el repositorio de colaboracion principal. Su [`CONTRIBUTING.md`](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/CONTRIBUTING.md) indica que no recibe contribuciones externas. Esto limita lo que puede inferirse sobre CI y release internos.

## Resumen ejecutivo

Grok Build es una referencia especialmente util para CodeMyCode porque tambien esta construido principalmente en Rust y separa runtime, tools, workspace, persistencia, sandbox y superficies de usuario. Ofrece TUI, modo headless y ACP, y maneja procesos, subagentes y sesiones a una escala muy superior.

Su leccion central no es copiar 79 crates, sino separar responsabilidades y distinguir dos capas que CodeMyCode hoy mezcla:

- **Politica:** que operacion se permite, se pregunta o se deniega.
- **Enforcement:** que puede hacer realmente el proceso en el sistema operativo.

Grok Build implementa Landlock/Seatbelt, pero tambien documenta defaults y escapes que CodeMyCode no debe heredar. La arquitectura objetivo debe tomar su worker y sandbox como inspiracion, con un perfil seguro activado por defecto y comportamiento fail-closed.

## Mapa de arquitectura

```mermaid
flowchart LR
    UI["TUI / headless / ACP"] --> SH["Shell y sesiones"]
    SH --> AG["Agent runtime"]
    SH --> TR["Tool registry / bridge"]
    SH --> PM["Process manager"]
    TR --> WS["Workspace / VCS / checkpoints"]
    TR --> MCP["MCP / skills / memoria / web"]
    WS --> SB["Sandbox Landlock / Seatbelt"]
    SH --> EV["JSONL de eventos + indices"]
    AG --> LLM["Sampler / proveedor"]
```

El workspace Rust contiene 79 miembros. El README asigna filesystem, VCS, ejecucion y checkpoints al crate de workspace y mantiene separados agente, shell/runtime, tools y composicion ([arquitectura oficial](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/README.md#L95-L106)). El agente agrupa prompt, tools, recordatorios, compactacion y modelo sin depender de una interfaz concreta ([agent crate](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-agent/README.md#L3-L9)).

### Implicacion para CodeMyCode

El actual `engine.rs` concentra ruteo, loop LLM, parseo, approvals, ejecucion y correcciones por rol. Conviene extraer fronteras pequenas primero, sin multiplicar crates prematuramente:

```text
runtime | agents | tools | policy | sessions | workers
```

Tauri debe ser la aplicacion de escritorio y el coordinador de UI. El codigo generado debe ejecutarse en un worker separado, sometido a la politica y sandbox efectivos de su sesion.

## Funcionamiento del loop

El agente recibe tool calls estructurados del sampler, persiste la respuesta, ejecuta herramientas y vuelve a muestrear hasta finalizar, cancelar o alcanzar limites ([loop](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-shell/src/session/acp_session_impl/turn.rs#L1832-L1948)). El runtime contempla:

- streaming de texto, razonamiento y tools;
- compactacion automatica por umbral de tokens;
- interjecciones del usuario;
- skills, memoria, MCP y recordatorios;
- recuperacion de autenticacion;
- contratos de salida y completion requirements;
- reintentos con backoff y limites;
- cancelacion y cierre explicito.

En CodeMyCode, el limite fijo de diez rondas es util como proteccion, pero el estado se infiere desde texto y el quality gate depende de marcadores. La mejora deberia ser una maquina de estados por turno con presupuestos independientes:

| Presupuesto | Motivo |
| --- | --- |
| Pasos LLM | Evitar loops de razonamiento. |
| Tool calls | Evitar automatizacion descontrolada. |
| Tiempo total/tool | Poder cancelar y recuperar. |
| Tokens/coste | Control economico y compactacion. |
| Fan-out/profundidad | Acotar subagentes. |
| Bytes de salida/snapshot | Proteger memoria y disco. |

Los completion contracts deben ser datos validados, no busquedas como `status:` o `changed_files:` dentro del texto.

## Tools, concurrencia y procesos

Grok Build registra herramientas de filesystem, busqueda, edicion, shell, LSP, web, memoria, skills, subagentes, scheduler, monitores e imagen. El dispatch local usa una interfaz `WorkspaceOps`; no es una VM ni un servicio remoto ([dispatch](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-shell/src/session/acp_session_impl/tool_dispatch.rs#L10-L33)).

Las llamadas aprobadas pueden ejecutarse concurrentemente; operaciones sobre el mismo archivo comparten un lock ([tool concurrency](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-shell/src/session/acp_session_impl/tool_calls.rs#L387-L480)). Su process manager ofrece background task IDs, streaming, espera, consulta posterior y terminacion SIGTERM -> SIGKILL ([background tasks](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-pager/docs/user-guide/20-background-tasks.md#L3-L42)).

CodeMyCode hoy ejecuta `sh -c` dentro del proceso, acumula toda la salida con `.output()` y no establece una frontera completa de timeout, streaming o process group. Prioridades:

1. Process manager con PID/grupo, timeout y cancelacion escalonada.
2. Salida acotada con spill a artefacto.
3. Escrituras atomicas y locks por archivo/workspace.
4. Hash/version al leer y validacion antes de escribir para detectar cambios concurrentes.
5. Background tasks persistibles y visibles.
6. Worktrees para escritores paralelos.

Cada tool debe declarar capacidades `read`, `write`, `execute`, `network` y `destructive`. El scheduler y la policy consumen esas capacidades; el nombre del rol no debe otorgarlas implicitamente.

## Subagentes

Grok Build crea sesiones hijas con contexto propio, ejecucion paralela y un resumen para el padre ([guia](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-pager/docs/user-guide/16-subagents.md#L3-L5)). Un spawn puede indicar tipo, modelo/esfuerzo, capability mode, background, CWD, reanudacion y worktree. La profundidad esta limitada a uno en la implementacion estudiada.

CodeMyCode puede mantener su jerarquia de empresa, pero debe incorporar:

- contexto y journal separados por activacion;
- contratos de entrada/salida por rol;
- capability mode aplicado tecnicamente;
- reanudacion por activation/session ID;
- fan-out y profundidad acotados;
- worktree para cualquier hijo escritor concurrente;
- sintesis del padre con evidencias de todos los hijos.

Un worktree previene conflictos accidentales; no es una frontera de seguridad.

## Persistencia y recuperacion

Cada sesion de Grok Build conserva `updates.jsonl` como log autoritativo, historial del modelo, TODOs, rewind, señales, compactacion y metadata de subagentes ([layout](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-pager/docs/user-guide/17-sessions.md#L22-L39)). SQLite FTS5 funciona como indice de busqueda, no como unica fuente ([persistencia](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-pager/docs/user-guide/17-sessions.md#L264-L286)).

CodeMyCode debe conservar SQLite como modelo consultable y agregar un journal append-only. Campos recomendados:

- prompt/request ID, modelo, stop reason, tokens y coste;
- lifecycle completo de cada tool call;
- policy y sandbox efectivos;
- parent/child session IDs;
- version/hash de la definicion del agente;
- compactacion y resumen aplicado;
- PID/process group y estado recuperable;
- snapshot/diff y cuota de retencion.

En el arranque, cualquier `running` sin worker vivo debe pasar transaccionalmente a `interrupted`, nunca quedar aparentemente activo ni asumirse completado.

## ACP y separacion de superficies

Grok Build expone un modo ACP con proceso persistente, sesiones y eventos JSON-RPC para mensajes, pensamiento, tools, permisos y planes ([ACP](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-pager/docs/user-guide/15-agent-mode.md#L70-L112)).

Adoptar ACP completo desde el primer cambio puede ser excesivo, pero su frontera conceptual es correcta:

```mermaid
sequenceDiagram
    participant UI as React/Tauri
    participant RT as Runtime worker
    participant DB as Session store
    participant TL as Tool layer
    UI->>RT: session/prompt(run_id)
    RT->>DB: append input + admitted
    RT-->>UI: run.started
    RT->>TL: tool.proposed(call_id)
    TL-->>UI: approval.required
    UI->>TL: approval.reply
    TL->>DB: running -> completed/error
    TL-->>UI: tool.updated
    RT->>DB: assistant.completed
    RT-->>UI: run.completed
```

Una API tipada independiente de React permite pruebas headless, CLI futura, recuperacion y reemplazo de UI sin reescribir el motor. La ventaja competitiva de CodeMyCode sigue siendo visual; no hay motivo para copiar la TUI.

## Sandbox y permisos: lo valioso

Grok Build combina hooks, reglas `deny/ask/allow`, grants recordados, una lista de lecturas seguras y prompts ([pipeline](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-pager/docs/user-guide/22-permissions-and-safety.md#L9-L26)). El sandbox usa Landlock en Linux y Seatbelt en macOS y se aplica al proceso ([sandbox](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-pager/docs/user-guide/18-sandbox.md#L3-L5)).

Patrones a adoptar:

- separar decision semantica de enforcement del kernel;
- reglas deny-first;
- perfil por sesion;
- policy efectiva auditable;
- configuracion de red independiente de filesystem;
- prompts solo como excepcion, no como unica barrera.

## Sandbox y permisos: limites que no deben copiarse

La documentacion oficial expone limitaciones relevantes:

1. El sandbox esta apagado por defecto.
2. El perfil `workspace` permite leer el host y escribir CWD, `~/.grok` y temporales.
3. El bloqueo de red de procesos hijos funciona en Linux, no en macOS; tools HTTP in-process conservan red.
4. Perfiles built-in pueden continuar sin enforcement si la plataforma no lo soporta; solo un custom deny solicitado explicitamente falla cerrado ([limitaciones](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-pager/docs/user-guide/18-sandbox.md#L172-L190)).
5. No es una VM y no protege de vulnerabilidades del kernel.
6. Una regla `Bash(git *)` puede aprobar toda la cadena `git status && rm -rf /` antes de analizar segmentos ([semantica shell](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-pager/docs/user-guide/22-permissions-and-safety.md#L242-L260)).
7. Las rutas directas se comparan sin canonicalizar symlinks ([rutas](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-pager/docs/user-guide/22-permissions-and-safety.md#L266-L276)).
8. Los hooks fallan abiertos ante ausencia, crash o timeout ([hooks](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-pager/docs/user-guide/22-permissions-and-safety.md#L334-L338)).
9. Plan mode bloquea edit tools, pero no todas las escrituras por Bash ni subagentes ([plan mode](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-pager/docs/user-guide/19-plan-mode.md#L155-L166)).

Politica recomendada para CodeMyCode:

- ejecutar cada sesion en un worker separado;
- perfil workspace activado por defecto;
- fail-closed si el perfil seleccionado no se puede instalar;
- lectura limitada al workspace y allowlist explicita, no a todo el host;
- canonicalizar y validar de nuevo justo antes de abrir/escribir;
- evaluar todos los segmentos del shell y rechazar sintaxis no entendida;
- modo Analyze/Plan transversal: sin write ni execute para tools, shell o hijos;
- negar por defecto `.env`, llaves, credenciales y areas sensibles de `.git`;
- exigir trust antes de cargar instrucciones, hooks o plugins del proyecto;
- separar red del proceso Tauri y del worker.

Aplicar un sandbox irreversible al proceso Tauri completo podria romper UI, proveedores y actualizaciones. El worker es la frontera adecuada.

## Calidad, release y licencia

El snapshot contiene una suite Rust muy extensa y el README recomienda test/check/clippy por crate debido al costo del workspace ([desarrollo](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/README.md#L113-L120)). El export publico no incluye workflows de GitHub y los binarios oficiales se distribuyen desde x.ai, por lo que el arbol no demuestra por si solo el pipeline interno completo. Windows se declara best-effort.

La licencia raiz es Apache-2.0 y existen ports con notices de terceros ([licencia](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/README.md#L127-L140)). Copiar codigo exige revisar Apache-2.0, NOTICE y atribuciones especificas. La recomendacion para CodeMyCode es adoptar conceptos y escribir implementacion propia.

Pruebas que CodeMyCode debe priorizar a partir de esta referencia:

- traversal, symlink, canonicalizacion y TOCTOU;
- comandos encadenados, wrappers y shell no parseable;
- timeout, cancelacion y procesos huerfanos;
- concurrencia sobre el mismo archivo/workspace;
- crash/recovery del journal;
- plan/analyze contra shell e hijos;
- sandbox no disponible y expectativa fail-closed;
- worktree apply y conflictos;
- E2E con proveedor LLM simulado.

## Decision Adopt / Adapt / Avoid

### Adoptar

- Runtime separado mediante worker y protocolo tipado.
- Tool bridge/registry y lifecycle observable.
- Process manager con background, streaming y kill.
- Journal de eventos, sesiones reanudables y compactacion.
- Capability modes aplicados al registro de tools.
- Worktrees para escritores concurrentes.
- Sandbox del SO y reglas deny-first.
- Contratos de entrada/salida y presupuestos para subagentes.

### Adaptar

- Mantener SQLite y complementarlo con journal, no reemplazarlo por JSONL.
- Traducir el dashboard TUI a la experiencia desktop visual.
- Adaptar subagentes planos a la jerarquia organizacional actual.
- Introducir una frontera ACP-inspired antes de comprometerse con todo el estandar.
- Añadir MCP/plugins solo tras trust, sandbox y pin de version.

### Evitar

- Sandbox apagado o fail-open.
- Allow por prefijo sobre una cadena shell completa.
- Matching de rutas sin canonicalizar.
- Hooks como barrera de seguridad si fallan abiertos.
- Configuracion ejecutable del proyecto sin trust.
- Aplicar sandbox al proceso Tauri completo.
- Copiar la escala de 79 crates antes de estabilizar interfaces.
- Reemplazar la diferenciacion visual por una TUI.
