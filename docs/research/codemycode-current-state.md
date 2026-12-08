# CodeMyCode: funcionamiento y estado tecnico actual

> **Línea base histórica previa a la fase 1.** Para el estado vigente usar [`../planes/README.md`](../planes/README.md), [`../INDICE.md`](../INDICE.md) y las fichas de [`../modulos/`](../modulos/). Este documento conserva el diagnóstico que originó los cambios; no describe la implementación final de este corte.

## Resumen ejecutivo

CodeMyCode es una aplicacion de escritorio Tauri 2 que combina una interfaz React con un motor Rust de agentes, proveedores LLM, herramientas sobre el workspace, aprobaciones, persistencia SQLite y checkpoints. El flujo principal funciona y las pruebas Rust existentes pasan, pero el limite de seguridad del producto todavia depende demasiado de validaciones heuristicas dentro del mismo proceso.

Antes de ampliar funciones conviene consolidar cinco invariantes: una identidad canonica de workspace, confinamiento real de filesystem/procesos, ejecucion concurrente aislada, resultados de herramientas tipados y coherencia atomica entre conversacion y archivos. Sin ellas, agregar mas agentes o automatizacion aumenta el radio de impacto.

## Arquitectura observada

```mermaid
flowchart LR
    U["Usuario"] --> R["React / App.tsx"]
    R -->|"invoke + eventos"| I["Comandos IPC Tauri"]
    I --> S["Estado global Rust"]
    S --> D["SQLite por workspace"]
    S --> E["Motor de agentes"]
    E --> L["Proveedor LLM"]
    E --> T["Herramientas de archivos y shell"]
    E --> C["Checkpoints"]
    T --> W["Workspace real"]
    C --> W
    E -->|"agent-engine-event"| R
```

Componentes principales:

| Capa | Responsabilidad | Fuente |
| --- | --- | --- |
| Interfaz | Workspaces, chats, historial, aprobaciones, configuracion y telemetria. | [`src/App.tsx`](../../src/App.tsx), [`src/components/`](../../src/components/) |
| IPC/estado | Registro de comandos, proyecto activo, ejecuciones, confianza y aprobaciones. | [`src-tauri/src/lib.rs`](../../src-tauri/src/lib.rs) |
| Orquestacion | Ruteo, ciclo de LLM, delegacion, parseo y ejecucion de herramientas. | [`src-tauri/src/agent/engine.rs`](../../src-tauri/src/agent/engine.rs) |
| Definicion de agentes | Carga de `AGENTS_INDEX.md`, prompts e instrucciones por rol. | [`src-tauri/src/agent/parser.rs`](../../src-tauri/src/agent/parser.rs), [`agents/`](../../agents/) |
| Proveedores | OpenAI, OpenRouter, Gemini y Codex OAuth. | [`src-tauri/src/llm.rs`](../../src-tauri/src/llm.rs) |
| Persistencia | Chats, ramas, turnos, mensajes, activaciones, permisos y memoria. | [`src-tauri/src/db.rs`](../../src-tauri/src/db.rs) |
| Recuperacion | Copias before/after, manifiestos, diferencias y restauracion. | [`src-tauri/src/snapshot.rs`](../../src-tauri/src/snapshot.rs) |

## Flujo de una solicitud

1. React envia `chat_id`, prompt, configuracion, modo historico y una ruta de workspace.
2. Rust registra un turno, persiste el mensaje y crea un checkpoint `before`.
3. Se reconstruye la cadena ancestral de la rama activa.
4. El CEO inicia el motor. El ruteo heuristico puede delegar CEO -> CTO -> Tech Lead -> developer.
5. Cada agente construye su prompt, consulta memorias y realiza hasta diez iteraciones de LLM/herramientas/delegacion.
6. Lecturas se ejecutan directamente; escrituras y shell pasan por reglas, confianza o aprobacion interactiva.
7. Al terminar se crea un checkpoint `after`, se guarda el reporte y el turno queda cerrado.
8. Los eventos actualizan la cascada, logs, herramientas y tokens de la interfaz.

La cascada actual es recursiva y secuencial. Los padres auto-enrutados retornan directamente el reporte del hijo; no existe una fase garantizada de sintesis ni paralelismo real dentro del motor.

## Fortalezas actuales

- Separacion razonable entre UI, motor, proveedores, base de datos y snapshots.
- Auditoria local de activaciones y llamadas de herramientas.
- Aprobacion previa para mutaciones y shell, con preview y reglas recordables.
- Ramas conversacionales, checkpoints before/after y restauracion de archivos.
- Soporte para instrucciones, skills y memoria por proyecto.
- Cancelacion cooperativa de llamadas LLM.
- 43 pruebas unitarias Rust cubren partes del parser, motor, LLM, SQLite y snapshots.
- El build web y el gate local de release pueden completarse en el estado actual.

Estas fortalezas son una base util; no sustituyen un limite de seguridad fuera del modelo ni garantias transaccionales.

## Registro de riesgos

### Criticos

#### CMC-01: la identidad del workspace no esta cerrada en backend

La base activa se toma del estado global, pero varias operaciones aceptan nuevamente una ruta enviada por la WebView. La persistencia puede corresponder al proyecto A mientras herramientas y checkpoints operan sobre B.

**Impacto:** auditoria incorrecta, permisos aplicados al proyecto equivocado y ampliacion del impacto si la WebView se compromete.

**Recomendacion:** `select_project` debe producir un `WorkspaceId`; el backend conserva la ruta canonicalizada y los demas comandos solo reciben el ID.

#### CMC-02: confinamiento de rutas incompleto

La validacion de rutas nuevas no rechaza de forma estructural todos los componentes `..`, y los recorridos/restore pueden seguir enlaces simbolicos fuera del workspace.

**Impacto:** lectura, escritura o restauracion fuera de la carpeta seleccionada.

**Recomendacion:** resolver cada operacion contra un descriptor de raiz; rechazar rutas absolutas y `ParentDir`; usar semantica `openat`/`cap-std` o equivalente y decidir explicitamente la politica de symlinks.

#### CMC-03: shell sin sandbox de sistema operativo

`run_command` usa un shell con `current_dir(workspace)`. Una lista de substrings no constituye aislamiento; no hay limite robusto de tiempo/salida ni terminacion inmediata del arbol de procesos.

**Impacto:** un comando aprobado o mal clasificado puede leer/escribir cualquier recurso accesible al usuario, usar red o quedar bloqueado indefinidamente.

**Recomendacion:** separar politica de permisos de enforcement; aplicar perfiles de sandbox por proceso/workspace, timeout, kill del grupo de procesos, output acotado y politica de red.

#### CMC-04: concurrencia por chat, no por workspace

Dos chats del mismo proyecto pueden mutar archivos y tomar snapshots simultaneamente. Las aprobaciones pendientes se indexan globalmente por un ID numerico que puede colisionar entre bases distintas.

**Impacto:** cambios intercalados, snapshots incoherentes y resolucion de la aprobacion equivocada.

**Recomendacion:** scheduler y lock de mutacion por `WorkspaceId`; claves de aprobacion globalmente unicas que incluyan workspace, sesion y tool call.

#### CMC-05: checkpoints costosos y restauracion no atomica

Cada checkpoint puede copiar hasta 100 MiB y un turno exitoso crea dos. No hay retencion ni deduplicacion; archivos sensibles menores de 2 MiB pueden copiarse. Restore elimina/escribe directamente y puede quedar a mitad.

**Impacto:** crecimiento sin limite, duplicacion de secretos y workspace parcialmente restaurado.

**Recomendacion:** snapshots basados en contenido/Git, exclusiones de secretos, retencion y GC; restaurar primero a staging y aplicar con journal/rollback.

### Altos

#### CMC-06: analisis puede clasificarse como mutacion

El clasificador de cambios usa marcadores demasiado amplios. La frase "realiza un analisis" contiene `realiza` y puede forzar la cadena tecnica y exigir una escritura aunque la intencion sea solo lectura.

**Recomendacion:** modo explicito `analyze/plan/build` con una politica de herramientas, no una lista de verbos; los modos de solo lectura deben ser inmutables en backend.

#### CMC-07: resultados de herramientas inferidos desde texto

Exito, bloqueo y cambio real se deducen inspeccionando strings. Un comando con exit code no cero o una edicion sin coincidencia pueden terminar contabilizados como completados.

**Recomendacion:** resultado estructurado `{status, exit_code, changed, stdout_ref, stderr_ref, error_kind}`; los quality gates consumen esos campos, no palabras dentro del output.

#### CMC-08: ramas conversacionales y filesystem pueden divergir

Fork y rewind ajustan punteros SQLite sin sincronizar siempre los archivos. La interfaz tampoco ofrece navegacion completa entre ramas, y algunas acciones destructivas ocurren con un clic.

**Recomendacion:** una operacion de timeline debe ser atomica sobre conversacion + snapshot, mostrar diff previo, pedir confirmacion y exponer un selector de ramas.

#### CMC-09: estado final demasiado permisivo

Un reporte sin contrato completo puede asumirse `done`; un agente `blocked` puede propagarse como cierre exitoso del turno. Los padres no siempre vuelven a sintetizar o validar el resultado del hijo.

**Recomendacion:** maquina de estados tipada y cerrada; `done` solo cuando se cumplan precondiciones verificables; sintesis final obligatoria con evidencia agregada.

#### CMC-10: secretos y OAuth no son portables ni durables

El almacenamiento seguro solo esta implementado realmente en macOS. El refresh de Codex no persiste de forma completa tokens/expiracion rotados, y el estado visual puede declarar desconexion o conexion incorrectamente.

**Recomendacion:** keyring multiplataforma, modelo de credencial versionado, refresh single-flight y persistencia atomica; estado OAuth derivado de una comprobacion backend.

#### CMC-11: frontera de confianza de instrucciones y datos

Un workspace puede reemplazar prompts de agentes. Las lecturas automaticas y snapshots no excluyen por defecto `.env` u otros secretos; contenido local puede enviarse al proveedor LLM y quedar en SQLite/checkpoints sin cifrado.

**Recomendacion:** aviso de confianza previo a cargar instrucciones del repo, deny-list sensible por defecto, vista de datos que saldran del equipo y politica de retencion/exportacion/borrado.

#### CMC-12: WebView y UX de operaciones de riesgo

La CSP esta desactivada. La UI permite cambiar proyecto/eliminar chat durante ejecuciones, mantiene una sola aprobacion global y restaura/reutiliza historial sin confirmacion suficiente. Faltan controles de foco, teclado y responsive.

**Recomendacion:** CSP estricta, cola de aprobaciones por sesion, estados busy por workspace, confirmacion con diff y una capa de estado mas pequena que el actual `App.tsx` monolitico.

## Persistencia y recuperacion

La base por proyecto usa tablas para chats, ramas, turnos, mensajes, activaciones, checkpoints, herramientas, permisos y memoria FTS. El modelo ancestral de turnos permite Replace/Fork/Rewind, pero varias escrituras relacionadas no estan dentro de una transaccion y no hay recuperacion de estados `running` tras un crash.

La memoria durable es global al proyecto, no a una rama, y no se revierte con el historial. Esto debe ser una decision de producto explicita: memoria compartida y timeline son dos fuentes de verdad diferentes.

## Calidad, build y release

Verificado durante el analisis inicial:

- `npm run build`: correcto.
- `cargo test`: 43/43 correctos.
- `npm run release:check`: correcto para build sin bundle/firma.
- `cargo fmt --all -- --check`: falla sobre cambios locales actuales.
- `git diff --check`: detecta espacios finales en cambios locales actuales.

Brechas:

- No hay tests de componentes React ni E2E real UI <-> Tauri.
- El smoke test solo confirma que el proceso permanece vivo unos segundos.
- No hay CI, pin de Node/Rust, lint/audit en el gate ni verificacion de firma/notarizacion final.
- Los metadatos siguen siendo genericos (`tauri-app`, `A Tauri App`, autor `you`) y no hay archivo `LICENSE`.

## Orden recomendado antes de nuevas funciones

1. Definir `WorkspaceId`, canonicalizacion y locks por workspace.
2. Implementar perfiles `analyze`, `plan` y `build` con capacidades cerradas.
3. Introducir sandbox de filesystem/proceso y politica de secretos.
4. Tipar tool calls, estados de turno y evidencias.
5. Hacer atomicos timeline, snapshots y recuperacion tras crash.
6. Separar runtime/API de las superficies React/TUI futuras.
7. Incorporar worktrees para ejecuciones mutadoras concurrentes.
8. Añadir tests adversariales, E2E y CI reproducible.

El documento [comparativo](./comparison-and-roadmap.md) transforma estas prioridades en decisiones concretas usando OpenCode, Grok Build y `other-code` como referencias.
