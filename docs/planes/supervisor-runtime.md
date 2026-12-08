# Supervisor de ejecuciones e instancias

**Estado:** supervisor durable pendiente; `ReviewGate` estructural inicial implementado en fase 1.  
**Prerequisito:** configuración de rutas/modelos y budgets validada (cumplido en fase 1).  
**Entrega:** steering durante ejecución, identidad y control individual, reasignación segura, revisión obligatoria y observabilidad durable.

## Problemas que resuelve

- El estado actual identifica agentes por rol y puede sobrescribir activaciones repetidas.
- El CEO espera recursivamente a los hijos y no consume instrucciones mientras espera.
- Un segundo mensaje en el chat activo se rechaza.
- La cancelación es global por chat y no puede detener una instancia o proceso concreto.
- Los eventos son efímeros; una reconexión de UI no puede reconstruir la ejecución.
- Cambiar el modelo de una llamada viva sería inseguro y difícil de auditar.

## Frontera propuesta

Crear `src-tauri/src/run_control.rs` con un `RunRegistry` indexado por `(WorkspaceId, ChatId)` y por `RootRunId`. Cada raíz mantiene un conjunto de `AgentRunControl` indexado por `AgentRunId`, nunca por `agent_id`.

```text
RunRegistry
└─ RootRunControl
   ├─ root_run_id / workspace_id / chat_id / objective_revision
   ├─ SupervisorInbox wake signal
   ├─ root cancellation
   └─ AgentRunControl[]
      ├─ run_id / parent_run_id / supersedes_run_id
      ├─ agent_id / task summary / attempt
      ├─ connection / provider / model / budgets
      ├─ local cancellation
      └─ status / review / evidence
```

La señal de cancelación debe conservar estado (`CancellationToken` o `watch<Option<CancelCause>>`) para evitar notificaciones perdidas. Causas mínimas: `UserStop`, `Reassign`, `ObjectiveReplaced`, `ParentCancelled`, `Timeout` y `Shutdown`.

## Bucle del principal

El futuro del CEO queda bajo un `RunSupervisor` que continúa atendiendo la cola mientras espera:

```rust
loop {
    drain_durable_inbox().await?;
    tokio::select! {
        result = &mut ceo_future => break result,
        _ = inbox_changed.changed() => continue,
        _ = heartbeat.tick() => persist_heartbeat()?,
        cause = root_cancel.cancelled() => return cancel_root(cause).await,
    }
}
```

SQLite es la fuente de verdad; la señal solo despierta. Ningún mensaje se pierde si llega antes de crear el receptor o durante un reinicio.

### Mensaje adicional durante un run

1. Persistir mensaje y comando con `command_id` idempotente.
2. Devolver acuse inmediato a la UI.
3. Construir contexto compacto: objetivo/resumen, revisión, instancias activas, modelos, budgets, últimos eventos y evidencia.
4. El principal decide de forma estructurada: mantener, añadir contexto, reemplazar objetivo, repriorizar, cancelar o reasignar.
5. Aplicar solo si `expected_revision` sigue vigente.
6. Al cambiar objetivo, incrementar `objective_revision`; resultados antiguos quedan `superseded` y no pueden ejecutar nuevos efectos.

## Reasignación de agente o modelo

No se muta una inferencia en curso:

1. Validar conexión/modelo y registrar `reassign_requested`.
2. Cancelar solo la instancia objetivo y sus procesos.
3. Esperar salida confirmada y liberar leases/tools.
4. Marcar la instancia anterior `superseded`.
5. Crear nuevo `run_id`, `attempt + 1` y `supersedes_run_id` con la nueva ruta.
6. Entregar el nuevo informe al superior y aplicar el mismo `ReviewGate`.

Si una tool mutante queda en estado incierto, no se reintenta: la raíz pasa a `needs_review`.

## ReviewGate técnico

Separar ejecución y revisión. Una instancia puede terminar su ejecución como `done`, `blocked`, `cancelled`, `failed` o `superseded`; un resultado `done` permanece `needs_review`/pendiente de integración hasta el veredicto superior. Solo el superior puede producir `review_accepted` después de verificar:

- correspondencia con la tarea y revisión vigentes;
- archivos cambiados/inspeccionados;
- evidencia y resultados de build/tests;
- budgets y tools usados;
- bloqueos y riesgos;
- ausencia de outputs de una revisión obsoleta.

Veredictos: `accept`, `correct`, `retry`, `escalate`. Un modelo pequeño puede redactar el informe, pero el superior debe corregirlo o rechazarlo cuando no cumple el contrato.

La fase 1 ya obliga y muestra estos veredictos, pero todavía después de ejecutar efectos en el workspace compartido. La fase 2 entrega identidad/journal/inbox; no puede declarar revisión previa a integración hasta consumir la frontera de efectos de fase 3. Allí cada hijo escritor trabajará en worktree/checkpoint aislado, entregará diff+evidencia y solo `accept`/`correct` aplicarán el cambio. `retry`/`escalate` descartarán o inmovilizarán ese conjunto de efectos.

## Persistencia aditiva

Añadir migraciones transaccionales e idempotentes, sin borrar las tablas actuales:

- `orchestrator_runs`: raíz, chat/turno, objetivo/revisión, estado y cancelación.
- extensión de `activations`: IDs de run/padre/reemplazo, intento, ruta/modelo, budgets, uso, heartbeat y causa terminal.
- `supervisor_inbox`: comando idempotente, target, revisión esperada, payload y resultado.
- `run_events`: journal append-only con cursor autoincremental.
- extensión de `tool_calls`: run, revisión, `operation_key`, fase de efecto y timestamps.

Al arrancar tras un crash:

- runs/activaciones vivos pasan a `interrupted`;
- tools `running` pasan a `unknown`;
- comandos en procesamiento no se ejecutan de nuevo silenciosamente.

## Eventos e IPC

Comandos objetivo:

- `start_agent_run`
- `submit_run_instruction`
- `control_agent_run`
- `get_active_run`
- `get_run_snapshot`
- `list_run_events(after_event_id)`

`send_user_message` y `stop_agents` se mantienen como adaptadores temporales.

Eventos mínimos: raíz/instancia iniciada y terminal, modelo resuelto/fallback, budget actualizado, hijo creado, tool iniciada/terminada/desconocida, steering recibido/aplicado/rechazado, cancelación, reasignación, reemplazo y revisión.

Cada transición y evento se guardan en la misma transacción; Tauri emite después del commit. La UI recupera cualquier pérdida mediante el cursor durable.

## Concurrencia y seguridad

- No mantener mutex durante `.await`, DB o emisión Tauri.
- No poseer a la vez mutex de registry e instancia.
- Estados terminales usan transición SQL condicional y no vuelven a `running`.
- `expected_revision` bloquea órdenes desde UI obsoleta.
- `command_id` evita aplicar mensajes duplicados.
- Un reemplazo espera la salida real del proceso anterior.
- En esta fase se permiten identidades independientes sin paralelizar escritores.

## Pruebas de aceptación

- Migrar una DB actual dos veces conserva datos y no duplica esquema/eventos.
- Un mensaje enviado mientras el CEO espera a un hijo se procesa sin crear otra raíz.
- Una señal previa a la espera no se pierde.
- Cancelar un hijo no cancela raíz ni otros hijos.
- Reasignar crea otro `run_id`/modelo y deja el anterior `superseded`.
- Una revisión obsoleta no ejecuta tools ni puede aceptarse.
- **Gate compartido con fase 3:** un hijo rechazado no altera el workspace principal; su diff aislado queda auditable y descartable.
- Un efecto incierto termina en `needs_review`, sin reintento automático.
- Cien comandos concurrentes no producen deadlock y conservan orden durable.
- Tras reinicio, trabajo vivo queda `interrupted` y tools vivas `unknown`.
- Snapshot/eventos exponen padre, tarea, ruta, budget, tools, evidencia, review y cancelación sin secretos.
