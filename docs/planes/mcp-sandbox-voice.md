# MCP, sandbox, perfiles de ejecución y voz

**Estado:** catálogo/configuración MCP y modo guardado implementados; lifecycle, enforcement y voz pendientes.  
**Regla de activación:** `ExecutionMode::Autonomous` no autoejecuta MCP ni shell. El shell legacy continúa mediado por aprobación en el host hasta fase 3; ningún MCP local ni nueva autonomía se activa antes del worker y sandbox fail-closed.  
**Dependencias:** supervisor, journal e identidades de run.

## Arquitectura común

```text
React / captura de voz
        │ IPC por IDs
        ▼
RunSupervisor ─ SupervisorInbox ─ EventJournal
        │
 ToolRegistry ─ PermissionEngine
        ├─ McpManager ─ ExtensionWorker / NetworkBroker
        └─ SandboxExecutor ─ RunWorker ─ ProcessManager

VoiceFacade ─ StatusProjection(EventJournal)
            └ SupervisorInbox
```

El host conserva proveedores LLM, credenciales, journal y supervisión. Los workers no reciben claves de proveedor ni acceso directo a DB/keychain. Todo efecto atraviesa `ToolRegistry → PermissionEngine → enforcement`.

## Evento común

Persistir antes de emitir un envelope versionado con secuencia, workspace, chat, run, correlation ID, tipo, payload redactado y timestamp. La UI recupera desde `after_seq`; voz y MCP no inventan canales de estado paralelos.

## Catálogo MCP

Baseline ya implementado en `runtime_config.rs` y Settings: `context7` y `chrome-devtools` se restauran si faltan, eliminan duplicados/mutaciones y conservan únicamente `disabled`; comando/args son de solo lectura. Esto no inicia procesos ni descubre tools.

Separar definición incorporada de override de usuario:

- `BuiltinMcpDefinition`: ID reservado, revisión, transporte, `required_presence=true`, `builtin=true`.
- `McpBuiltinOverride`: únicamente `disabled`.
- `McpCustomServer`: ID, transporte, auth ref, scopes, timeouts y `disabled`.

Built-ins requeridos:

```text
chrome-devtools → npx -y chrome-devtools-mcp@latest
context7        → npx -y @upstash/context7-mcp@latest
```

El backend reconstruye las definiciones al cargar, conserva solo `disabled` y neutraliza update/delete/suplantación de IDs reservados mediante reconciliación canónica. `@latest` es el manifest lógico solicitado: un instalador seguro debe resolver versión exacta e integridad, cachearla y requerir una actualización explícita; nunca descargar/ejecutar silenciosamente durante un turno.

### Transportes

- `stdio`: ejecutable absoluto resuelto, argv sin shell, entorno limpio, JSON-RPC por stdin/stdout y stderr acotado.
- `streamable_http`: HTTPS por defecto, auth por referencia, redirects controlados y revalidación DNS/IP.
- SSE legado: solo compatibilidad explícita.
- OAuth remoto: `CredentialBroker` con PKCE/estado por servidor y tokens en keychain.
- Instancia separada por workspace para no compartir estado entre proyectos.

### Lifecycle

`disabled → configured → needs_install → starting → initializing → ready`, con estados `degraded`, `needs_auth`, `failed`, `stopping`, `stopped` y `policy_blocked`.

El inicio es lazy. El manager realiza `initialize`, capabilities, `tools/list` paginado, cache por hash, invalida con `tools/list_changed`, vigila proceso/ping, reconecta con backoff limitado y cierra de forma ordenada antes de matar el grupo.

### Tools y permisos

Identidad interna `mcp://<server>/<tool>` y alias por turno `mcp__<server>__<tool>[_hash]`. Nombres, descripciones y schemas son entrada no confiable: validar tamaño, procedencia y colisiones.

Antes de mostrar una tool al modelo y otra vez antes de ejecutarla, comprobar run/agente, servidor/tool, filesystem/red/browser/secrets, perfil/grants, schema hash, timeout y máximo de salida. Las annotations MCP orientan; nunca conceden autoridad.

- `chrome-devtools`: perfil Chrome aislado por defecto; adjuntar navegador personal/cookies/tabs requiere confirmación específica.
- `context7`: red abierta a documentación; queda `policy_blocked` en restrictive sin scope permitido.
- Cancelación aborta HTTP o termina el grupo stdio. Una respuesta tardía no puede aplicar estado.
- Output completo va a artefacto acotado; el modelo recibe resumen/truncamiento.

## Perfiles de ejecución

| Capacidad | Restrictive | Controlled | Autonomous |
|---|---|---|---|
| Lectura | allowlist; secretos denegados | workspace acotado | workspace acotado |
| Escritura | denegada salvo temp del run | ask/grant exacto | dentro de lease/worktree |
| Comandos | argv allowlisted y read-only | ask y siempre sandbox | capability aprobada |
| Red de tools | denegada | ask por host/capacidad | allowlist aprobada |
| MCP | filtrar capacidades prohibidas | ask según riesgo | scopes aprobados |
| Exterior/secretos/destrucción | deny o confirmación crítica | igual | igual |
| Sandbox ausente | fail-closed | fail-closed | fail-closed |

Orden: hard deny → perfil → capacidades del agente → declaración tool → grant vigente → evaluación request → ask/allow/deny. `deny` siempre gana. Cambiar a un perfil más amplio durante un run exige confirmación y un worker nuevo/revalidado.

## Worker y ProcessManager

Crear `codemycode-worker`, idealmente uno por run, con protocolo local autenticado/versionado, heartbeat, entorno limpio, temp propio y policy compilada. No accede a DB, keychain ni secretos.

`ProcessManager` reemplaza `sh -c ... .output()`:

- `{program,args,cwd,env_refs}` tipado; shell complejo es otra tool de alto riesgo;
- stdout/stderr incremental, cuotas, artefactos y secuencia;
- timeouts de inicio/inactividad/total y límites de procesos/CPU/memoria;
- process group/job object con terminación de todo el árbol;
- estado consultable y `cancellation_failed` si no se confirma la muerte.

Filesystem debe usar handles capability-based/no-follow, revalidar al abrir/escribir, proteger symlinks/reparse/hardlinks y hacer escrituras atómicas. “Trust workspace” migra a grants acotados con expiración/revisión y nunca desactiva sandbox.

Providers LLM conservan red/secretos en host. Workers no tienen sockets directos: tools HTTP usan un `NetworkBroker` por run/host/método/TTL con defensa de redirects, DNS rebinding e IP privada. Si el backend sandbox requerido no existe, shell/MCP local devuelven `sandbox_unavailable`; no hay fallback al host.

## VoiceFacade

Voz es una vista/control del principal, no un agente con permisos directos:

```text
Micrófono → STT → VoiceFacade
                    ├─ StatusQuery → StatusProjection → respuesta
                    └─ orden → SupervisorInbox → principal → ack/rechazo
```

Cada sesión se liga a `workspace_id + chat_id + target_run_id?`. Intenciones: estado, explicar plan, añadir contexto, reemplazar objetivo, cambiar prioridad, pausar/cancelar/reintentar, reasignar y cambiar modelo. Órdenes críticas muestran la transcripción y exigen confirmación.

Política objetivo que deberá aplicar `VoiceFacade` por código:

- normalmente dos frases y 40–50 palabras;
- sin código, tags o paths por defecto;
- nombres funcionales tomados del mapa documental;
- explicar qué, dónde funcionalmente, por qué y estado;
- detalle técnico solo bajo solicitud;
- resumen hablado y detalle visible cuando sea largo;
- nunca leer secretos ni output no confiable.

MVP: push-to-talk con `MediaRecorder`, indicador/stop, límites de audio, STT como adaptador separado, `speechSynthesis`, texto visible/editable, sin hot mic y sin guardar audio crudo. VoiceFacade solo escribe inbox; el principal ejecuta o rechaza.

## Orden de implementación

1. IDs, cancellation token, journal e inbox.
2. ToolRegistry, PermissionEngine, CapabilityFS y ProcessManager.
3. Worker y backends sandbox fail-closed.
4. Catálogo MCP dividido, instalador pinneado y manager contra servidor fake.
5. Activar los dos built-ins dentro del manager y sus scopes.
6. Steering y cancelación/reasignación individual.
7. VoiceFacade de texto/estado.
8. Push-to-talk, STT/TTS y permisos de micrófono.
9. Matriz E2E por sistema operativo antes de declarar autonomía soportada.

## Pruebas de aceptación críticas

- Built-ins borrados/mutados/duplicados se restauran conservando `disabled`; un custom no usa IDs reservados.
- Handshake, paginación, schema stale, colisiones, crash/reconnect, timeout y cancelación se prueban con servidor fake, sin descargar `@latest` en CI.
- SSRF, redirects y fuga de auth quedan bloqueados; Chrome personal requiere permiso.
- Traversal, symlink/reparse, TOCTOU, hardlinks, entorno con secretos, red y procesos nietos se prueban adversarialmente.
- Sandbox ausente devuelve error y jamás ejecuta en host, incluso en autonomous.
- Dos escritores no obtienen el mismo lease.
- Consulta de voz usa snapshot/cursor correcto; salida cumple longitud y no filtra paths/código/secretos.
- Una orden de voz solo se encola, acciones críticas requieren confirmación y el principal puede cancelar/reasignar mientras espera.
- Audio denegado, grande, fallido o cancelado no queda persistido.
