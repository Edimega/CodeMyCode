# Módulo: runtime y supervisión de agentes

## Estado actual

`engine.rs` ejecuta una cascada recursiva y secuencial dentro de un `ExecutionContext`. La configuración contiene varias conexiones; al iniciar cada activación se resuelve el perfil del rol, su ruta primaria/fallbacks y sus límites. La raíz conserva un sufijo reciente del chat que quepa; los hijos empiezan sin ese historial y reciben tarea, memoria relevante y reportes acotados.

El `ReviewGate` obliga al superior a emitir un veredicto parseable por cada hijo, incluido el auto-ruteado. `retry`/`escalate` mantienen el cierre en `needs_review`; `accept`/`correct` resuelven ese hijo. Los veredictos se emiten en `AgentState`. La comunicación interna Caveman está forzada y el CEO solo proyecta al usuario el contenido válido de `<final_response>`.

Los límites actuales cubren entrada, salida, total y pasos por rol. La estimación previa usa una cota conservadora de bytes UTF-8 más framing y bloquea antes de llamar; el uso reportado por el proveedor se valida de nuevo y se contabiliza incluso si la respuesta se rechaza.

## Flujo actual por rangos

- 1–391: eventos, estado efímero, cancelación y métricas.
- 392–603: skills y contexto superficial del workspace.
- 604–1310: delegación, reportes acotados, `ReviewGate` y proyección CEO.
- 1311–1433: historia y presupuestos.
- 1434–2036: `run_agent_task`, resolución de ruta, fallback y loop LLM.
- 2037–3952: tools, permisos, aprobación, filesystem/shell y parsers.
- 3953–4985: tests; 4986–fin: containment y memoria.

## Fronteras objetivo

- `AgentRunRegistry`: run/parent/child IDs durables y heartbeats.
- `SupervisorInbox`: steering inmediato mientras el principal espera.
- `ContextBroker`: docs/símbolos primero, fragmentos después.
- `BudgetLedger`: input/output/total/pasos/tiempo/tools/archivos.
- `ReviewGate`: superior valida, corrige, reintenta, escala o rechaza.
- `Scheduler` + leases/worktrees: escritores aislados y cancelación individual.

## Invariantes

Ya vigentes: un hijo no recibe el historial del chat por defecto; el padre no puede cerrar sin veredicto estructural; la respuesta interna del CEO no se filtra al usuario; los budgets se aplican por código. `RunCancellation` conserva el estado y registra el waiter antes de una segunda comprobación para no perder una cancelación; su alcance sigue siendo todo el chat.

Pendientes: `AgentState` aún se indexa por rol, no por instancia; cancelación y espera siguen siendo por chat; no existe inbox/journal ni reasignación en caliente. El runtime tampoco consulta `docs/INDICE.md` automáticamente ni ofrece lectura por rangos; skills y `READ_FILE` están acotados, pero no existe recuperación por símbolos. Además, el hijo modifica hoy el workspace compartido antes de la revisión: un rechazo no revierte efectos. La garantía de “aceptar antes de integrar” requiere worktree/checkpoint por hijo, diff y lease en la fase de frontera de efectos.

## Verificación

`cargo test` cubre selección de historia, límites pre/post llamada, resolución/clasificación para fallback, review estructural y proyección CEO. Un servidor fake que pruebe el salto integrado entre rutas sigue pendiente, igual que instancias, steering, cancelación individual, integración aislada y recuperación descritos en [`../planes/supervisor-runtime.md`](../planes/supervisor-runtime.md).
