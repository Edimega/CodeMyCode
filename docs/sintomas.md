# Síntoma → dónde mirar

> Ruta rápida para correcciones. Si un arreglo cambia la causa o el destino, actualizar esta tabla.

| Síntoma | Dónde mirar primero | Nota |
|---|---|---|
| Un agente usa ruta/modelo inesperado | `runtime_config.rs:113–238`; `llm.rs:227–313`; `engine.rs:1434–1713`; `Sidebar.tsx:1057–1111` | Verificar override exacto del `agent_id`, conexión habilitada, primary y fallback; la tarjeta dice ruta actual/último intento. |
| El fallback no salta al siguiente proveedor | `engine.rs:1652–1713`; `llm.rs:102–185,427–453` | Solo errores clasificados como transitorios habilitan fallback; auth/config/schema fallan sin saltar. |
| Un subagente consume demasiado contexto | `engine.rs:408–810,1343–1377,1553–1605,2896–3079` | Los hijos empiezan sin historia; skills/READ_FILE ya tienen techo, pero faltan docs-first, símbolos y lectura por rangos. |
| El budget bloquea antes de llamar | `llm.rs:368–426`; `engine.rs:1343–1433,1605–1743` | La cota previa es conservadora por bytes; aumenta el perfil solo si system+tarea necesarios exceden el límite. |
| El hijo termina y el superior no puede cerrar | `engine.rs:811–978,1492–1549,1747–1829,1937–2003` | Debe existir un veredicto por hijo. `retry`/`escalate` dejan `needs_review`; revisar notas y estado del hijo. |
| Un hijo rechazado ya dejó cambios | `engine.rs:1434–2036,2663–3173`; `planes/mcp-sandbox-voice.md` | Limitación vigente: efectos sobre workspace compartido ocurren antes del review; falta worktree/checkpoint/lease por hijo. |
| No se puede enviar una corrección durante una ejecución | `App.tsx:699+`; `lib.rs:1537+`; `planes/supervisor-runtime.md` | UI/backend aún bloquean un segundo mensaje del chat; falta `SupervisorInbox`. |
| Stop detiene todo o deja un comando vivo | `engine.rs:121–159,1434+,3145–3173`; `lib.rs:1731+` | La señal no se pierde, pero cancelación es por chat y shell no tiene process manager/kill de grupo. |
| Login/logout Codex cambió una ruta | `lib.rs:1058–1156,1304–1373`; `Sidebar.tsx:620–675` | Es un bug: OAuth solo debe cambiar credenciales/estado de conexión y preservar rutas/borradores. |
| OAuth Codex expira durante una sesión | `llm.rs` (`resolve_codex_access_token`); `lib.rs` (OAuth/Keychain) | Un refresh token puede renovar aunque falte access token, pero la renovación de inferencia aún no persiste token/expiración ni usa single-flight entre procesos. |
| Una clave funciona en macOS pero no persiste en otro SO | `lib.rs:681–960` | El backend no macOS falla cerrado; falta keyring portable. |
| Una clave reaparece o se pierde al editar conexiones | `lib.rs:394–630,681–960` | Revisar placeholder, mirror legacy↔runtime y origen canónico; las pruebas cubren clear/replace/delete/migración. Keychain+origen+archivo aún no son una transacción. |
| Un modelo local no conecta | `runtime_config.rs:404–555`; `llm.rs:454–493,1090+`; `Sidebar.tsx:880+` | Custom OpenAI-compatible exige URL válida; HTTP se limita a loopback y la conexión/ruta deben estar habilitadas. |
| Un proveedor devuelve tools o salida parcial | `llm.rs` (parsers Anthropic/OpenAI/Gemini/Codex) | Solo se aceptan terminales de texto conocidos; `tool_use/tool_calls`, límites, filtros, razones ambiguas y un SSE Codex sin `response.completed` fallan cerrados. Tools nativas son fase posterior. |
| `context7` o `chrome-devtools` desaparece/muta | `runtime_config.rs:240–282`; `Sidebar.tsx:1100+` | `reconcile_builtins` debe restaurar definición y conservar solo `disabled`; aún no los ejecuta. |
| MCP figura habilitado pero no ofrece tools | `Sidebar.tsx:1100+`; `planes/mcp-sandbox-voice.md` | Solo existe catálogo/configuración. Lifecycle/discovery se bloquea hasta worker+sandbox. |
| Cambiar Restrictive/Controlled/Autonomous no altera permisos | `runtime_config.rs:75–86`; `Sidebar.tsx:1150+`; `seguridad-herramientas.md` | Hoy es política persistida y la UI lo declara; no hay enforcement/sandbox por perfil todavía. |
| Se autoriza una ruta fuera del workspace | `lib.rs` (`validate_selected_workspace`); `engine.rs:2357–2507,4986+`; `seguridad-herramientas.md` | IPC coteja el workspace canónico y explorador/skills omiten symlinks; aún falta una frontera robusta capability-based frente a TOCTOU/hardlinks. |
| Una lectura intenta abrir `.env`/clave/credencial | `engine.rs` (`is_sensitive_workspace_path`, `execute_tool_request`) | Se bloquean nombres sensibles comunes y `..`; es heurístico. Una futura capability `secret_read` debe cubrir excepciones auditadas. |
| “Trust project” permite demasiado | `App.tsx:1066–1094`; `lib.rs:2957–3000`; `engine.rs` (`trusted_workspace_can_auto_approve`) | Es un grant amplio de sesión, aunque ahora usa workspace canónico, nunca autoaprueba secretos/política y bloquea `.codemycode`; migrará a capabilities acotadas. |
| Un secreto aparece en tool calls o checkpoints | `engine.rs` (`audit_input_json`, shell); `snapshot.rs`; `db.rs` | Writes sensibles se auditan redactados y snapshots omiten nombres comunes/symlinks. Shell indirecto y outputs aún pueden filtrar secretos hasta ProcessManager+sandbox+redacción. |
| Una skill inyecta contenido desde fuera | `lib.rs` (`skills_dir_for_workspace`); `engine.rs` (`load_relevant_project_skills`) | Directorio y archivos symlink se rechazan/omiten. Si aparece, revisar una carrera TOCTOU; falta CapabilityFS. |
| Un comando cuelga o produce salida enorme | `engine.rs:3145–3173` | Falta timeout, streaming, cuota de salida y kill del árbol de procesos. |
| Dos chats pisan los mismos archivos | `lib.rs:1537+`; futuro scheduler/leases | El lock es por chat, no por workspace/recurso. |
| La tarjeta pierde modelo/budget/revisión al recargar | `AgentTracker.tsx:4–278`; `App.tsx:462–690` | La observabilidad nueva es efímera y por rol; journal/run IDs durables son fase 2. |
| Caveman aparece en la respuesta final | `parser.rs:280–462`; `engine.rs` (`project_ceo_final_response`, `run_agent_task`) | El parser lo fuerza internamente; el CEO debe usar un `<final_response>` válido. Una fuga indica fallo de proyección. |
| Checkpoints ocupan demasiado o congelan la app | `snapshot.rs:193–375`; `lib.rs:1462,1537–1975` | Copia completa before/after permanece en el camino del turno. |
| UI no carga o WebView queda expuesto | `tauri.conf.json`; `index.css` | CSP continúa desactivada y fuentes se cargan desde Google. |
| Una skill carga demasiado texto | `engine.rs:408–506`; knowledge en `App.tsx` | Hay techo 4 KiB por skill/12 KiB total, pero la selección sigue siendo coincidencia simple y no disclosure progresivo estándar. |
| Una tool intenta tocar `.codemycode` o política del agente | `engine.rs` (`request_targets_reserved_internal_path`, `request_targets_policy_path`) | `.codemycode` está bloqueado; `.git`, `AGENTS.md`, `CLAUDE.md`, `agents/`, `.agents/`, `.claude/` y `.codex/` nunca heredan trust ni permisos recordados y exigen aprobación fresca. |
| Documentación no coincide con el código | `docs/INDICE.md` y ficha del módulo | Ejecutar `actualizar-docs`; no explorar todo el repositorio de nuevo. |
