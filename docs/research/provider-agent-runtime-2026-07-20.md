# Proveedores, contexto y runtime multiagente — síntesis de implementación

Fecha de corte: 2026-07-20. Este documento convierte la investigación de OpenCode, `other-code`, Grok Build y documentación oficial en contratos para CodeMyCode. Distingue **hecho observado**, **decisión** y **fase futura**; no afirma que las fases futuras ya existan.

## 1. Fuentes y procedencia

- OpenCode: release [`v1.18.3`](https://github.com/anomalyco/opencode/releases/tag/v1.18.3) y contraste con [`dev@3033afba`](https://github.com/anomalyco/opencode/commit/3033afba5134c486dc3f8f5ae96c8b653285eeda).
- Grok Build: [`a881e670`](https://github.com/xai-org/grok-build/commit/a881e6703f46b01d8c7d4a5437683546df30449d), export Apache-2.0 de un monorepo interno.
- `other-code`: árbol local sin Git, README ni licencia verificable. Solo se usan patrones; no se copia código.
- Contratos oficiales: [autenticación Anthropic](https://platform.claude.com/docs/en/manage-claude/authentication), [Messages API](https://platform.claude.com/docs/en/api/messages/create), [tool use](https://platform.claude.com/docs/en/agents-and-tools/tool-use/how-tool-use-works), [streaming](https://platform.claude.com/docs/en/build-with-claude/streaming), [OpenRouter API](https://openrouter.ai/docs/api/reference/overview), [routing OpenRouter](https://openrouter.ai/docs/guides/routing/provider-selection), [proveedores OpenCode](https://opencode.ai/docs/providers/) y [autenticación Codex](https://learn.chatgpt.com/docs/auth.md).

## 2. Diagnóstico de CodeMyCode

### Hechos observados al iniciar la investigación

- `ExecutionContext` contiene un único `LlmConfig`; todos los roles usan el mismo proveedor/modelo.
- Cada hijo recibe el historial completo del chat y hasta cinco skills completas.
- El límite es diez llamadas, no tokens; el uso se conoce después de gastar.
- La auto-delegación devuelve directamente el reporte del último hijo.
- UI y backend bloquean mensajes nuevos en el mismo chat mientras corre la cascada.
- La cancelación es por chat, no por run/hijo; shell no tiene process manager ni sandbox real.
- No existen Anthropic nativo, OpenAI-compatible local, MCP runtime, voz, scheduler, worktrees ni journal append-only.
- Caveman inicia activo, pero puede apagarse y afecta también la respuesta final.

### Consecuencia

Añadir proveedores como ramas a `call_llm` no resuelve el producto. Primero hacen falta identidad estable de conexión/modelo, sesión hija, presupuesto, eventos y revisión; luego MCP, sandbox y voz pueden apoyarse en esas fronteras.

### Cambios iniciados a partir de la investigación

La fase 1 ya incorporó schema runtime v1, conexiones simultáneas, rutas/fallbacks/modelo/budgets por rol, Anthropic Messages de texto, local OpenAI-compatible, credenciales por conexión/origen, MCP base reconciliados, hijos sin historia del chat, cota previa de contexto, validación posterior de uso, `ReviewGate` estructural, Caveman interno y proyección natural del CEO. Settings y AgentTracker exponen la configuración y los veredictos sin afirmar enforcement inexistente.

No se considera resuelto: identidad por instancia, paralelismo, inbox/steering, cancelación o reasignación individual, journal/recovery, review antes de integrar efectos, tool use/streaming Anthropic, MCP operativo, sandbox/worker, skills lazy por símbolo/rango y voz. La revisión actual ocurre después de que un hijo pudo modificar el workspace compartido.

## 3. Lecciones de OpenCode

### Proveedores y OAuth Codex

OpenCode identifica cada modelo como `providerID/modelID`, mantiene varios proveedores activos y cachea por conexión/modelo. Los locales son OpenAI-compatible con `baseURL`; OpenRouter conserva sus headers de atribución. El OAuth Codex es un plugin aislado con PKCE, callback/headless, account ID, refresh single-flight y persistencia; no está mezclado con API keys generales.

**Adoptar:** `ProviderCatalog`, `CredentialBroker`, `TransportRegistry` y rutas exactas por agente.

**Adaptar:** conservar Codex OAuth como integración separada y auditar que el flujo esté autorizado para la aplicación. La documentación oficial confirma inicio ChatGPT para superficies Codex, pero no convierte un client ID ajeno en API pública general.

**Evitar:** JSON `0600` como única protección de credenciales y auth pendiente indexada solo por provider.

### MCP

OpenCode soporta stdio, Streamable HTTP/SSE, OAuth, estados de conexión, refresh dinámico, paginación, timeouts y permisos por tool. El toolset denegado se elimina antes de llegar al modelo.

**Contrato CodeMyCode:** `McpManager` separado del proveedor; cada server tiene estado, transporte, health, namespace, scopes, timeout, tools y permisos. `context7`/`chrome-devtools` viven en catálogo interno `required+builtin`; la configuración solo conserva `disabled`.

### Skills y contexto

OpenCode publica al inicio nombre, descripción y ubicación de una skill y carga el cuerpo solo al invocarla. Trunca tool output en prompt, conserva el artefacto completo, poda resultados antiguos y compacta con agente/modelo específico.

**Contrato CodeMyCode:** descubrir `.agents/skills/**/SKILL.md`, indexar metadata y aplicar disclosure progresivo. La documentación del proyecto cumple el mismo patrón: índice → ficha → símbolo/rango → archivo.

### Subagentes

Los hijos son sesiones con `parentID`, contexto propio, modelo y permisos derivados; reciben el prompt de tarea, no el historial completo. Se reanudan por `task_id` y se cancelan con el padre.

**Brechas a superar:** OpenCode no exige un review gate técnico y los mensajes nuevos esperan a que la sesión quede idle. CodeMyCode requiere revisión obligatoria y un inbox activo durante esperas.

## 4. Lecciones de `other-code` para Anthropic

### Autenticación

El árbol muestra precedencia compleja de API key/OAuth/cloud, refresh single-flight en proceso, lock entre procesos, relectura después del lock y refresh token rotatorio. También muestra riesgos: fallback a credenciales en texto plano y rutas privadas/específicas del cliente.

**Decisión:** CodeMyCode integra Anthropic por el contrato público: API key en `x-api-key` o Workload Identity cuando corresponda. OAuth/endpoints/client IDs privados de Claude Code no se copian. El fallo al persistir un refresh debe hacer fallar la operación; nunca se informa éxito solo en memoria.

### Messages API

Anthropic no es “otro Chat Completions”. `system` es separado; la conversación usa bloques; un `tool_use` del asistente se responde como `tool_result` de usuario con el mismo ID. La API es stateless y exige reconstruir la historia válida.

Invariantes del futuro `ConversationCompiler`:

1. Alternancia/agrupación válida de roles.
2. `tool_use.id` único.
3. Un resultado por llamada y siempre después de ella.
4. Thinking/signatures vinculados al modelo que los emitió.
5. System, user, skills, MCP y tool output conservan procedencia.
6. La transcripción canónica es independiente del payload de proveedor.

### Streaming, retries y efectos

El patrón sólido acumula eventos por bloque/índice, no sobrescribe uso acumulado con ceros, comparte abort entre stream/backoff/tools y distingue conexión, primer byte, inactividad y deadline total.

**Regla crítica objetivo:** fallback/retry automático solo antes de que se emita o ejecute una herramienta. Después de un efecto, repetir el turno puede duplicar cambios. La fase 1 clasifica errores transitorios por intento LLM, pero todavía no tiene un effect ledger que pueda demostrar esta frontera entre iteraciones.

### Compactación y voz

La compactación útil crea una frontera y reinserta hechos de archivos, plan, skills y MCP; truncar caracteres no basta. Voz en `other-code` es STT sobre un WebSocket OAuth privado y termina como texto de prompt.

**Decisión:** voz no vive dentro de `AnthropicClient`. Será `VoiceFacade` configurable (captura/STT/TTS) que lee `EventTimeline` y escribe al `SupervisorInbox`; por defecto responde corto y no técnico.

## 5. Lecciones de Grok Build

Grok Build aporta worker persistente, tool bridge, process manager con streaming/kill, sesiones hijas con modelo/esfuerzo/capability mode, worktrees, journal `updates.jsonl`, compactación y sandbox Landlock/Seatbelt. [Subagentes](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-pager/docs/user-guide/16-subagents.md#L3-L5), [background tasks](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-pager/docs/user-guide/20-background-tasks.md#L3-L42), [sandbox](https://github.com/xai-org/grok-build/blob/a881e6703f46b01d8c7d4a5437683546df30449d/crates/codegen/xai-grok-pager/docs/user-guide/18-sandbox.md#L3-L5).

No se deben copiar sus fallos documentados: sandbox apagado/fail-open, matching sin canonicalizar symlinks, allow por prefijo de una cadena shell completa, hooks fail-open y plan mode que no bloquea todas las escrituras. CodeMyCode debe aplicar el perfil al worker, fallar cerrado y analizar cada segmento.

## 6. Arquitectura objetivo

```text
UI / VoiceFacade
       │ eventos + órdenes
       ▼
SupervisorInbox ─── EventTimeline / Journal
       │
Principal Session / ReviewGate
       │ crea y supervisa
       ├── Child Session A ─ ModelRoute A ─ Context/Budget A
       ├── Child Session B ─ ModelRoute B ─ Context/Budget B
       └── Child Session C ─ ModelRoute C ─ Context/Budget C
                │
                ▼
    ToolRegistry / McpManager
                │
 PermissionEngine + SandboxExecutor + WorkspaceLease

ModelRoute → ProviderCatalog → CredentialBroker → TransportRegistry → LLMEvent
ContextBroker → docs index → module/symbol → bounded fragments
```

### Estados obligatorios de un run

`queued → admitted → running → waiting_child|waiting_approval|paused → reviewing → completed|blocked|cancelled|interrupted`.

Cada transición registra run/parent, agente, tarea, modelo efectivo, budgets, policy/sandbox, tools, archivos, evidencia y causa. Al reiniciar, un `running` sin worker vivo se convierte en `interrupted`.

### SupervisorInbox

Clasifica cada mensaje nuevo como:

- consulta de estado (sin alterar plan);
- añadir contexto;
- reemplazar objetivo;
- cambiar prioridad;
- cancelar/pausar/reintentar hijo;
- reasignar tarea o modelo.

El principal procesa el inbox mientras espera, no después. Si una orden invalida un hijo, lo cancela y registra la reasignación antes de crear otro.

### ReviewGate

La base estructural de fase 1 ya exige un veredicto por hijo. La frontera durable y previa a integración sigue pendiente. Un resultado hijo solo puede quedar `accepted` si el superior:

1. valida que respondió al contrato;
2. comprueba evidencia y diff/valores;
3. corrige o pide reintento si falla;
4. sintetiza el resultado hacia arriba.

Un modelo pequeño puede proponer; la responsabilidad no se delega junto con el cómputo.

## 7. Matriz de proveedores

| Tipo | Auth | Wire actual / objetivo | Uso previsto | Restricción |
|---|---|---|---|---|
| OpenAI Platform | API key | Chat actual; Responses objetivo | modelos OpenAI facturados por API | no mezclar con sesión ChatGPT |
| Codex/ChatGPT | OAuth de producto | Responses Codex | acceso de suscripción cuando esté autorizado | adaptador separado; cuenta/scopes visibles |
| Anthropic | API key; workload identity futura | Messages texto actual; tools/stream futuros | Claude directo | tool blocks y system propios |
| OpenRouter | API key | Chat/Responses compatible | catálogo y routing multi-provider | privacidad/fallback explícitos |
| Gemini | API key/identidad Google futura | generateContent | modelos Google | capacidades normalizadas |
| Local/custom | opcional | OpenAI-compatible | Ollama/LM Studio/proxy | `base_url` validada; no asumir tools |

Una conexión almacena identidad/configuración; el secreto se referencia desde keyring. Un agente elige `connection_id + model`, no un enum global. Hoy el fallback es ordenado para errores transitorios de cada llamada; impedir retry/fallback después de efectos requiere el futuro effect ledger.

## 8. Presupuesto de contexto

El `ContextEnvelope` objetivo de cada hijo contendrá:

- objetivo y criterio de hecho;
- restricciones relevantes;
- resumen del padre;
- referencias documentales/símbolos;
- fragmentos de código estrictamente necesarios;
- límites de entrada, salida, total, pasos, tiempo, archivos y tool output.

La fase 1 ya rechaza el envío si system+tarea exceden el límite, selecciona la historia raíz reciente en orden y deja a los hijos sin historia del chat. La procedencia documental/simbólica, límites de archivos/tool output y el envelope tipado completo siguen pendientes.

## 9. Orden de implementación

1. **Completada como base:** configuración tipada, conexiones múltiples, Anthropic texto/local, modelo/fallback/budget por rol, MCP base reconciliados y review de toda delegación.
2. `AgentRunRegistry` durable + `EventTimeline` y estados por instancia.
3. `SupervisorInbox`, cancelación/reasignación individual y UI de steering.
4. `ContextBroker`, lectura por rangos, skills estándar lazy y compactación versionada.
5. Worker/process manager, leases/worktrees, perfiles y sandbox real.
6. `McpManager` funcional con trust/OAuth/permisos; activar los dos built-ins.
7. `VoiceFacade` sobre timeline/inbox, con respuestas breves y lenguaje no técnico.

## 10. Pruebas prioritarias

- Migración de config sin perder secretos ni selección. **Cubierta en fase 1.**
- Dos roles secuenciales con rutas/modelos/budgets distintos. **Cubierta en fase 1; simultaneidad espera run IDs/scheduler.**
- Hijo sin historia del chat y rechazo al exceder budget. **Cubierta en fase 1.**
- 429 antes de tools permite fallback; 401 o efecto iniciado no.
- Anthropic roles/bloques/uso y pares de tools con servidor simulado.
- MCP built-in borrado/mutado reaparece; `disabled` se conserva.
- Mensaje de reemplazo cancela solo hijos invalidados.
- ReviewGate impide aceptar evidencia insuficiente. **Cubierta estructuralmente; integración aislada pendiente.**
- Traversal/symlink/TOCTOU, shell encadenado, timeout/kill, red y sandbox ausente.
- Crash/recovery del journal y tool call sin duplicar efectos.

## Conclusión

La ventaja no proviene de acumular más tools, sino de hacer verificables las fronteras: sesión, contexto, modelo, credencial, efecto y revisión. OpenCode aporta catálogo/MCP/disclosure; `other-code`, los detalles de Anthropic y continuidad; Grok Build, worker/journal/sandbox. CodeMyCode puede superarlos combinando esas bases con steering inmediato, budgets duros, review obligatorio y visibilidad por instancia.
