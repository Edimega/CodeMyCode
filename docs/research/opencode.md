# OpenCode: arquitectura, funcionamiento y lecciones para CodeMyCode

## Alcance reproducible

El analisis principal se fijo en la release oficial [OpenCode v1.18.3](https://github.com/anomalyco/opencode/releases/tag/v1.18.3), commit [`127bdb30784d508cc556c71a0f32b508a3061517`](https://github.com/anomalyco/opencode/commit/127bdb30784d508cc556c71a0f32b508a3061517), publicada el 16 de julio de 2026. Como control de vigencia tambien se inspecciono la punta de `dev` del 20 de julio de 2026, commit [`3033afba5134c486dc3f8f5ae96c8b653285eeda`](https://github.com/anomalyco/opencode/commit/3033afba5134c486dc3f8f5ae96c8b653285eeda), cuyo paquete declaraba la version 1.18.4.

Esta distincion es importante: OpenCode evoluciona rapidamente y parte de su documentacion flotante describe piezas posteriores a la ultima release. Las afirmaciones de implementacion de este documento usan principalmente el tag fijado; las observaciones de `dev` se consideran direccion de desarrollo, no contrato estable.

## Resumen ejecutivo

OpenCode es una plataforma de agente de codigo, no solo una interfaz. Un mismo nucleo alimenta CLI, TUI, web, desktop Electron, SDK y API. Su mayor valor como referencia para CodeMyCode esta en las fronteras entre schema, runtime, servidor y clientes; la persistencia incremental; los tool calls tipados; y la coordinacion aislada por sesion.

No conviene convertir CodeMyCode en una copia de OpenCode. CodeMyCode tiene una propuesta distinta: una experiencia Tauri visual y una organizacion persistente de agentes especializados. La direccion recomendable es conservar esa superficie y adoptar contratos internos mas rigurosos.

## Mapa de arquitectura

```mermaid
flowchart LR
    C["CLI / TUI / Web / Desktop / SDK"] --> P["Protocolos tipados"]
    P --> S["Servidor local HTTP + eventos"]
    S --> R["Runtime por proyecto y sesion"]
    R --> A["Agentes y coordinador"]
    R --> T["Registro de tools"]
    R --> M["Proveedores LLM"]
    R --> D["SQLite + event store"]
    R --> G["Snapshots Git / worktrees"]
    T --> F["Filesystem / shell / LSP / MCP / web"]
```

El monorepo Bun/TypeScript separa schema, core/protocolo, servidor y clientes. Las instrucciones del repositorio hacen explicita la direccion de dependencias y evitan que un cliente dependa del servidor o de detalles internos del core ([AGENTS.md](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/AGENTS.md#L1-L5)). En la release estudiada existen 32 paquetes y varias superficies:

- `packages/opencode`: CLI, servidor y runtime principal.
- `packages/app`: interfaz SolidJS compartida.
- `packages/tui`: TUI sobre OpenTUI/Solid.
- `packages/desktop`: Electron como envoltorio de la app.
- paquetes de schema, core, protocol, server, client, SDK y plugins.

El servidor publica OpenAPI y eventos. La TUI conserva el mismo contrato cuando usa HTTP externo o un worker interno ([entrada TUI](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/opencode/src/cli/cmd/tui.ts#L189-L299)). Desktop arranca un sidecar local, espera su health check, lo protege con credenciales locales y lo cierra de forma controlada ([desktop server](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/desktop/src/main/server.ts#L55-L208)).

### Implicacion para CodeMyCode

No hace falta cambiar Tauri por Electron ni Rust por TypeScript. Si hace falta definir una frontera equivalente:

```text
React/Tauri -> comandos y eventos tipados -> runtime Rust -> workers/tools
```

Esa frontera puede seguir usando IPC de Tauri inicialmente. Lo importante es que UI y runtime intercambien IDs, estados y payloads versionados, no que compartan supuestos implicitos.

## Funcionamiento de un turno

El loop estable de OpenCode sigue, en esencia, esta secuencia:

1. Resuelve proyecto, directorio, sesion, agente y modelo.
2. Persiste el input del usuario y sus partes antes de invocar el modelo.
3. Registra permisos especificos de la solicitud.
4. Adquiere un coordinador por `sessionID`, evitando dos loops simultaneos para una misma sesion ([coordinacion](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/opencode/src/session/run-state.ts#L35-L104)).
5. En cada iteracion recarga el historial durable, evalua terminacion, subtareas y compactacion, y resuelve tools disponibles ([prompt loop](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/opencode/src/session/prompt.ts#L1081-L1347)).
6. Consume el stream del proveedor y persiste transiciones de texto, razonamiento, tool calls, tokens, coste, snapshots y patches.
7. Ante abort o error, finaliza las partes abiertas y convierte llamadas huerfanas en errores explicitos ([processor](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/opencode/src/session/processor.ts#L539-L597)).
8. Aplica reintentos especificos por proveedor sin perder la identidad del turno.
9. Compacta contexto cuando corresponde y cierra la sesion con un estado observable.

Esta secuencia evita que la UI sea la unica fuente del estado en curso. Tambien permite reconstruir que alcanzo a ocurrir si una vista se desconecta.

### Diferencia con CodeMyCode

CodeMyCode persiste mensajes y activaciones, pero su loop interpreta JSON/directivas incrustados en texto y deduce estados buscando strings. OpenCode recibe tool calls nativos validados y representa el lifecycle con partes estructuradas. Para CodeMyCode esto implica:

- admitir y persistir primero una solicitud;
- crear un `run_id` y un coordinador por chat/workspace;
- modelar `queued`, `running`, `awaiting_approval`, `completed`, `failed`, `cancelled` e `interrupted`;
- persistir cada frontera semantica antes de emitir el evento de UI;
- convertir activaciones de agentes en sesiones hijas reales.

## Agentes y subagentes

Los agentes se definen como datos: nombre, modo `primary`, `subagent` o `all`, prompt, modelo, opciones, limite de pasos y ruleset ([definicion](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/opencode/src/agent/agent.ts#L35-L55)). La release incluye Build, Plan, General, Explore y agentes internos de compactacion, titulo y resumen.

Los subagentes son sesiones hijas con `parentID`, contexto, modelo, agente y permisos derivados. Se pueden cancelar con el padre y reanudar por `task_id`; la profundidad esta acotada ([task tool](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/opencode/src/tool/task.ts#L92-L214)).

Lecciones aplicables:

- Un rol no debe ser una bifurcacion hardcodeada dentro del loop.
- La politica efectiva debe viajar con la activacion y filtrarse en el registro de tools.
- Cada hijo necesita presupuesto de pasos, tokens, tiempo, profundidad y fan-out.
- El padre debe sintetizar evidencia y no limitarse a devolver el ultimo texto del hijo.
- Los escritores paralelos necesitan worktrees o un scheduler de archivos.

La jerarquia CEO -> CTO -> especialistas de CodeMyCode se debe mantener como capa de producto. Internamente puede representarse con las mismas primitivas de sesion padre/hija, en lugar de una recursion especial por cada cargo.

## Registro de herramientas

OpenCode registra tools built-in, herramientas locales, plugins y MCP. Cada herramienta declara schema, valida argumentos, recibe `AbortSignal`, produce metadata y puede truncar la salida conservando el resultado completo como artefacto ([registry](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/opencode/src/tool/registry.ts#L178-L335), [tool contract](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/opencode/src/tool/tool.ts#L99-L145)). El conjunto final se filtra por agente, modelo, proveedor y permisos.

Un contrato minimo recomendable para CodeMyCode:

```text
ToolDefinition
  id, version, input_schema, capabilities, risk, concurrency_key

ToolCall
  call_id, run_id, agent_id, input, requested_at

ToolResult
  status, exit_code, changed, stdout_ref, stderr_ref,
  error_kind, started_at, finished_at, sandbox_profile
```

Los resultados voluminosos deben ir a artefactos acotados; el modelo recibe un resumen y una referencia. El timeout y la cancelacion deben formar parte del contrato, no ser convenciones opcionales de cada tool.

## Permisos y shell

El motor V1 combina `allow`, `ask` y `deny`, wildcards y la regla de que la ultima coincidencia gana. Mantiene solicitudes pendientes por request ID y `sessionID`; permite `once`, `always` o `reject`, y un rechazo solo cancela aprobaciones relacionadas con esa sesion ([permission service](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/opencode/src/permission/index.ts#L28-L172)).

Esto resuelve una debilidad directa de CodeMyCode: una sola aprobacion global no es suficiente para varios chats/agentes. La clave debe incluir al menos `workspace_id`, `session_id`, `run_id` y `call_id`.

Para shell, OpenCode analiza Bash y PowerShell con Tree-sitter, extrae patrones y directorios y solicita `external_directory` cuando se sale del worktree ([shell parser](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/opencode/src/tool/shell.ts#L257-L291)). Tiene timeout, salida acotada y terminacion, y detecta repeticiones identicas como posible `doom_loop`.

Sin embargo, el parser de comandos es una ayuda para decidir permisos, no un sandbox de sistema operativo. CodeMyCode debe combinarlo con aislamiento real. Tampoco conviene copiar los defaults permisivos de la release: el ruleset base permite `*`, y el codigo del tag pone lecturas de `.env` en `ask`, no en `deny` ([defaults](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/opencode/src/agent/agent.ts#L119-L136)).

## Proyecto, directorio y worktree

OpenCode distingue:

- **Proyecto:** identidad estable, normalmente derivada del repositorio Git.
- **Directory/sandbox:** ubicacion concreta de una sesion.
- **Workspace:** control plane local/remoto, aun experimental en la release.

Las instancias de runtime se cachean por directorio y se aislan entre si ([instance store](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/opencode/src/project/instance-store.ts#L37-L144)). El proyecto registra worktree y sandboxes y puede migrar relaciones de forma transaccional cuando cambia su identidad ([project](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/opencode/src/project/project.ts#L146-L310)).

CodeMyCode necesita una distincion similar antes de ampliar concurrencia:

- `ProjectId`: identidad durable.
- `WorkspaceId`: raiz canonicalizada y politica efectiva.
- `SessionId`: conversacion/activacion.
- `WorktreeId`: copia Git concreta usada por una sesion escritora.

El control plane remoto de OpenCode no aporta valor inmediato y debe posponerse.

## Persistencia, eventos y snapshots

OpenCode usa SQLite con WAL, foreign keys, `busy_timeout` y migraciones ([database](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/core/src/database/database.ts#L22-L55)). Persiste sesiones, padres, proyecto/workspace, mensajes, partes, tokens/coste, todos, revert, inputs admitidos y epochs de contexto ([session schema](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/core/src/session/sql.ts#L22-L176)).

Su event store guarda evento y proyeccion dentro de una transaccion con secuencia por agregado ([event store](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/core/src/event.ts#L205-L359)). Los snapshots usan un repositorio Git interno que excluye ignorados y archivos grandes y reutiliza objetos por contenido ([snapshot](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/opencode/src/snapshot/index.ts#L66-L75)).

CodeMyCode ya tiene un modelo relacional valioso. La recomendacion no es reemplazarlo, sino:

1. Activar WAL, constraints y migraciones formales.
2. Persistir mensaje, run, activacion y tool call de forma transaccional.
3. Agregar un journal append-only para recuperacion y auditoria.
4. Evaluar snapshots Git por contenido frente a las copias completas actuales.
5. Incorporar limites, exclusiones sensibles, retencion y GC.

## UI y sincronizacion

La UI de OpenCode trata el backend como fuente de verdad: consume eventos, usa heartbeat/reconnect, reconcilia por IDs y vuelve a listar permisos pendientes durante el bootstrap. Tambien virtualiza timelines extensos ([timeline](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/packages/app/src/pages/session/timeline/message-timeline.tsx#L18-L90)).

La division sugerida para el actual `App.tsx` de CodeMyCode es:

- facade tipada del backend;
- store de proyectos/sesiones;
- store de runs/agentes;
- cola de aprobaciones;
- timeline y artefactos;
- checkpoints/branches;
- settings, memoria y skills.

Cada evento debe llevar `event_id`, `workspace_id`, `session_id`, `run_id`, `agent_id`, `type`, `timestamp` y `payload`. Al reconectar, la UI consulta un snapshot de estado y luego aplica eventos posteriores; no debe asumir que recibio todos los eventos en vivo.

## Calidad, entrega y licencia

La release estudiada contiene 695 archivos `.test`/`.spec`. La CI oficial cubre Linux/Windows, HTTP API, cliente generado y Playwright E2E ([workflow](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/.github/workflows/test.yml#L23-L151)). El release genera CLI multiplataforma, hace smoke test y produce builds desktop para varias combinaciones de SO/arquitectura.

OpenCode tiene licencia MIT ([LICENSE](https://github.com/anomalyco/opencode/blob/127bdb30784d508cc556c71a0f32b508a3061517/LICENSE)). Adoptar patrones no exige copiar su implementacion. Si se copia codigo sustancial, se debe conservar el aviso y licencia. CodeMyCode debe definir su propia licencia antes de incorporar terceros.

## Decision Adopt / Adapt / Avoid

### Adoptar

- Coordinador y cancelacion por sesion.
- Tool registry tipado, schemas, abort y resultados acotados.
- Aprobaciones indexadas por request y sesion.
- Persistencia incremental y lifecycle explicito.
- Sesiones hijas para activaciones.
- Envelope de eventos estable y reconciliacion tras reconexion.
- Identidad separada de proyecto/directorio/worktree.
- CI con unitarias, integracion, E2E y smoke de release.

### Adaptar

- Mantener Tauri/Rust y crear una frontera de dominio equivalente a su API.
- Mantener jerarquia visual y modelarla con sesiones padre/hija.
- Usar snapshots Git solo si superan los checkpoints actuales en pruebas reales.
- Introducir background agents tras locks, presupuestos y recovery.
- Implementar reglas mas conservadoras que los defaults de OpenCode.

### Evitar

- Copiar un monorepo de 32 paquetes o su migracion V1/V2.
- Cambiar Tauri por Electron por paridad.
- Considerar el parser de shell un sandbox.
- Activar todas las tools por defecto.
- Añadir MCP, plugins, muchos proveedores o workspace remoto antes de asegurar el runtime.
- Basarse en documentacion flotante sin fijar commit.
- Asumir que las funciones experimentales tienen recuperacion post-crash completa.

## Orden de incorporacion sugerido

1. Coordinador y aprobaciones concurrentes por sesion/workspace.
2. Lifecycle durable de run, activacion y tool call.
3. Bus tipado y modularizacion de `App.tsx`.
4. Sesiones hijas navegables para la jerarquia actual.
5. Permisos por capacidad y limite canonicalizado de workspace.
6. Snapshots deduplicados, worktrees y recuperacion.
7. CI/E2E adversarial.
8. Solo entonces servidor local generico, MCP, plugins o clientes adicionales.
