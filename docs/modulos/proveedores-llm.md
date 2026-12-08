# Módulo: proveedores, modelos y credenciales

## Estado actual

`runtime_config.rs` define un catálogo versionado de conexiones, perfiles por rol, rutas de fallback, budgets, modo de ejecución y catálogo MCP. `llm.rs` resuelve `connection_id + model` en cada activación y soporta simultáneamente:

- OpenAI y OpenRouter mediante Chat Completions;
- Gemini mediante `generateContent`;
- ChatGPT Codex mediante OAuth PKCE y Responses/SSE;
- Anthropic mediante Messages API de texto;
- servidores OpenAI-compatible locales o remotos; HTTP solo en loopback y HTTPS permitido con URL validada;
- `Antigravity` preservado por compatibilidad, pero `call_llm` devuelve explícitamente “no implementado”.

Los endpoints oficiales se normalizan y no son editables; los custom HTTP solo aceptan loopback. El fallback avanza únicamente ante errores marcados como transitorios. Login/logout Codex modifica credenciales, no rutas. El esquema runtime acepta exactamente la versión 1.

## Contratos vigentes

- Varias credenciales pueden coexistir y cada rol puede heredar o sobrescribir primary/fallbacks/modelo/budgets.
- Las claves se redactan en IPC/archivo y se vinculan a id+origen canónico en Keychain de macOS; fuera de macOS la persistencia falla cerrada por ahora.
- Los campos legacy siguen siendo un espejo compatible: clear/replacement/alta se sincronizan sin resucitar secretos ni sobreescribir una edición runtime canónica.
- El límite de salida resuelto se envía al proveedor; contadores `u64` se saturan a `u32` sin wrap.

## Anthropic

La fase actual usa `POST /v1/messages`, `x-api-key`, `anthropic-version`, `system` separado, agrupación de roles y bloques de texto. Una respuesta de texto sin `stop_reason` final o con `max_tokens` se trata como incompleta. Si Anthropic devuelve `tool_use`, el adaptador falla explícitamente para que no se pierda una acción silenciosamente. OpenAI-compatible y Gemini también rechazan sus motivos conocidos de truncamiento/filtrado antes de cerrar un agente.

Pendiente: conversación canónica con `tool_use/tool_result`, streaming por bloques, thinking/signatures y Workload Identity. No se copian OAuth, client IDs ni endpoints privados de Claude Code.

## Local/OpenRouter/Codex

Los locales entran como OpenAI-compatible sin asumir tools. OpenRouter conserva headers de atribución y usa el routing configurado por CodeMyCode. Codex OAuth permanece separado de OpenAI Platform; un refresh token basta para intentar renovar aunque el access token falte, pero el resultado del refresh de inferencia aún no se persiste de forma atómica ni coordinada entre procesos. Un stream Codex solo cierra después de `response.completed`; deltas sin terminal se descartan.

Pendientes de arquitectura: `ProviderCatalog` de capacidades/salud, `CredentialBroker` portable, `TransportRegistry` por wire, eventos normalizados, reasignación en caliente y fallback consciente de efectos.

## Verificación

Hoy: `cargo test` cubre resolución de rutas por rol, endpoints, bodies, SSE Codex, Anthropic texto/uso/stop reason, finish reasons conocidos, clasificación de errores y migración/redacción de secretos. Pendiente: servidor fake que demuestre el salto real de ruta ante 429/529, tools/stream Anthropic, refresh concurrente y cancelación de transporte; nunca usar claves reales en tests.
