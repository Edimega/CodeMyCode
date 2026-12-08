# Plan maestro de evolución

> Este directorio contiene contratos de implementación, no capacidades asumidas. Cada fase debe cambiar su estado solo después de pasar sus pruebas de aceptación.

## Objetivo

Convertir CodeMyCode en un agente de código multi-proveedor y dirigido por un supervisor principal, con subagentes de contexto mínimo, modelo y presupuesto propios, revisión superior obligatoria, control individual, herramientas aisladas, MCP seguros y una interfaz de voz sobre el mismo plano de control.

## Principios no negociables

1. El agente principal planifica, supervisa, corrige y entrega la respuesta final.
2. Todo resultado de un hijo atraviesa un `ReviewGate` estructural del superior.
3. Cada instancia tiene identidad, tarea, modelo, presupuesto, permisos, cancelación y evidencia propios.
4. La documentación y los índices se consultan antes de cargar código; luego se abren solo archivos o rangos necesarios.
5. Los límites de tokens y efectos se aplican por código, no solo mediante prompt.
6. Ninguna conexión, evento, artefacto o base de datos persiste secretos en claro.
7. `restrictive`, `controlled` y `autonomous` nunca significan ejecutar sin sandbox.
8. MCP, shell, filesystem, navegador y voz convergen en un mismo registro de tools, permisos y eventos.
9. Caveman es compresión interna permanente; la respuesta final al usuario se proyecta en lenguaje natural.
10. La UI muestra estado real y no presenta configuración guardada como enforcement ya operativo.

## Fases

| Fase | Resultado | Estado al 2026-07-20 |
|---|---|---|
| 0. Investigación y contrato | Inventario, comparación, documentación multiagente y decisiones | Completada |
| 1. Configuración y routing | Conexiones simultáneas, Anthropic público de texto, local compatible, modelo/fallback/budget por rol, MCP base reconciliados y ReviewGate inicial | Completada (base, 110 tests Rust + build web) |
| 2. Supervisor durable | `RunId`, instancias, journal, inbox, steering, cancelación/reasignación individual y recuperación | Pendiente |
| 3. Frontera de efectos | `ToolRegistry`, permisos, CapabilityFS, ProcessManager, worker y sandbox fail-closed | Pendiente |
| 4. MCP operativo | Lifecycle local/remoto, health, auth, discovery, scopes, cancelación y cache de schemas | Pendiente; no activar antes de fase 3 |
| 5. Context broker y skills | Índices/símbolos, lecturas por rango, artefactos acotados, skills lazy y presupuestos adicionales | Pendiente |
| 6. Voz | StatusProjection, VoiceFacade, inbox, push-to-talk, STT/TTS y confirmaciones | Pendiente; depende de fase 2 |
| 7. Calidad de producto | Tests E2E por SO/proveedor, telemetría, recovery, CSP, release y evaluación de coste/calidad | Pendiente |

## Orden de dependencias

```text
Configuración/routing
        │
        ▼
Supervisor + journal + inbox
        │
        ├──────────────► VoiceFacade
        │
        ▼
ToolRegistry + PermissionEngine
        │
        ▼
Worker + ProcessManager + Sandbox
        │
        ├──────────────► MCP operativo
        └──────────────► autonomía controlada

Documentación + ContextBroker + skills lazy atraviesan todas las fases.
```

## Gates de cada fase

- Migración compatible e idempotente desde la configuración/base actual.
- Tests unitarios adversariales para límites, secretos, cancelación y estados inválidos.
- Build frontend y suite Rust completos.
- `git diff --check` limpio en archivos tocados.
- Ficha de módulo, índice, síntomas, decisiones y estado de este plan sincronizados.
- Auditoría independiente del agente principal sobre el trabajo delegado.
- Capacidades pendientes descritas explícitamente como pendientes en UI y documentación.

## Corte después de fase 1

Operativo: schema runtime v1; conexiones simultáneas; rutas/modelos/fallbacks/budgets por rol; Anthropic texto; OpenAI-compatible local; OAuth Codex separado de routing; credenciales redactadas y ligadas a origen; MCP incorporados reconciliados; Caveman interno; revisión superior estructural y visible; respuesta final natural del CEO.

No operativo todavía: instancias/run IDs, paralelismo, steering, cancelación o reasignación individual, review antes de integrar efectos, journal/recovery, sandbox/perfiles efectivos, ProcessManager, ejecución MCP, skills lazy por símbolos/rangos y voz. Estas ausencias son dependencias de las fases 2–6, no toggles ocultos.

## Planes detallados

- [`configuracion-chat-git-i18n.md`](configuracion-chat-git-i18n.md): modelo y Safety por chat, catálogos, MCP editable, idiomas y Git real.
- [`supervisor-runtime.md`](supervisor-runtime.md): instancias, steering, revisión superior, reasignación y journal.
- [`mcp-sandbox-voice.md`](mcp-sandbox-voice.md): frontera de efectos, MCP, perfiles de ejecución y voz.
- [`../research/provider-agent-runtime-2026-07-20.md`](../research/provider-agent-runtime-2026-07-20.md): evidencia comparativa y decisiones de proveedores/contexto.
