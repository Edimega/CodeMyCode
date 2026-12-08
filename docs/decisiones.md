# Decisiones vigentes (y su porqué)

> Estas entradas describen el diseño vigente u objetivo aprobado. “Objetivo” significa que aún puede faltar implementación; no debe presentarse como capacidad terminada.

## 2026-07-20 — `AGENTS.md` y `docs/` son el contrato canónico

**Por qué:** Codex y OpenCode leen `AGENTS.md`; Claude Code lo importa desde `CLAUDE.md`. El índice y las fichas permiten localizar cambios sin enviar archivos grandes ni duplicar código en prosa.
**Se revisaría si:** una plataforma deja de soportar el adaptador o el índice deja de caber como mapa compacto.

## 2026-07-20 — Mantener Tauri/React/Rust/SQLite y modularizar por fronteras

**Por qué:** el stack ya entrega UI desktop, host nativo y persistencia local. La evolución separará runtime, proveedores, permisos y eventos sin reescritura total ni abstracciones prematuras.
**Se revisaría si:** una frontera no puede probarse/aislarse dentro del proceso actual; en ese caso se extrae a worker, no se reemplaza toda la aplicación.

## 2026-07-20 — Todo trabajo operativo se representa como sesión hija supervisada (objetivo)

**Por qué:** cada hijo necesita contexto, modelo, presupuesto, permisos, cancelación y evidencia propios. El principal conserva planificación y un `ReviewGate` obligatorio antes de aceptar resultados.
**Se revisaría si:** una operación puramente local y determinista no justifica una sesión LLM; aun así debe quedar como evento auditable.

## 2026-07-20 — Contexto por disclosure progresivo y presupuestos duros (parcial)

**Por qué:** cada agente consulta primero índice, símbolos y resúmenes; solo después recibe archivos/rangos necesarios. Los límites deben cubrir entrada, salida, total, pasos, tiempo, archivos y tool output.
**Estado:** entrada/salida/total/pasos por rol, historia raíz acotada e hijos sin historia ya se aplican. Símbolos/rangos, tiempo, archivos y tool output quedan para `ContextBroker`.
**Se revisaría si:** métricas reales prueban que otro mecanismo mantiene mejor calidad con igual o menor coste.

## 2026-07-20 — Registro multi-proveedor y ruta modelo‑por‑agente (base implementada)

**Por qué:** varias conexiones deben coexistir y cambiarse sin mutar una configuración global. `ProviderCatalog`, `CredentialBroker`, `TransportRegistry` y `ModelRouter` separan identidad, secreto, transporte, capacidades y fallback.
**Estado:** conexiones, primary/fallbacks, modelo y budgets por rol ya se resuelven por activación. Catálogo de capacidades/salud, credenciales portables y reasignación en caliente siguen pendientes.
**Se revisaría si:** un proveedor exige una frontera incompatible; se añade un adaptador, no condiciones dispersas por el motor.

## 2026-07-20 — Anthropic se integra por API pública, no copiando OAuth privado

**Por qué:** la API pública documenta API keys/Workload Identity y Messages API. El OAuth de Claude Code y endpoints privados pertenecen a ese cliente y no son un contrato reutilizable para terceros.
**Se revisaría si:** Anthropic publica y autoriza explícitamente un flujo OAuth para aplicaciones desktop de terceros.

## 2026-07-20 — Event journal + SupervisorInbox antes de voz (objetivo)

**Por qué:** mensajes nuevos deben poder consultar estado, añadir contexto, reemplazar objetivo, repriorizar, cancelar o reasignar mientras el principal espera. Voz será otra entrada/salida sobre esos mismos eventos, no un segundo orquestador.
**Se revisaría si:** el protocolo no soporta recuperación tras crash o múltiples superficies; entonces se versiona, manteniendo el journal autoritativo.

## 2026-07-20 — Tres perfiles de ejecución con sandbox real (objetivo)

**Por qué:** `restrictive`, `controlled` y `autonomous` cambian permisos dentro de límites claros. Autonomía no habilita secretos, rutas externas o destrucción; las políticas se aplican en un worker con filesystem/red/procesos separados.
**Se revisaría si:** la plataforma no puede instalar el perfil solicitado; debe fallar cerrado o degradar explícitamente con aprobación, nunca simular aislamiento.

## 2026-07-20 — MCP base inmutables y deshabilitables (catálogo implementado)

**Por qué:** `context7` y `chrome-devtools` deben estar siempre en el catálogo para documentación actual y pruebas de navegador. El usuario puede deshabilitarlos, no borrarlos ni cambiar silenciosamente comando/args.
**Estado:** schema, reconciliación y UI existen. La validación de servidores custom y lifecycle/discovery/ejecución permanecen bloqueados hasta worker+sandbox.
**Se revisaría si:** el paquete cambia de nombre, distribución o requisitos de seguridad; se migra la definición versionada.

## 2026-07-20 — Caveman es una política interna, no un ajuste de usuario

**Por qué:** reduce comunicación entre agentes, pero la respuesta final necesita claridad natural. Se elimina el toggle y se separan mensajes internos de la proyección final.
**Estado:** el parser fuerza la política; el CEO debe emitir `<final_response>` y solo ese contenido llega al usuario.
**Se revisaría si:** telemetría reproducible muestra degradación de calidad o ahorro insignificante; la política se ajusta internamente, no como estado ambiguo por chat.

## 2026-07-20 — Migración incremental y compatibilidad primero

**Por qué:** el árbol tiene cambios preexistentes y datos locales. Las nuevas estructuras entran con valores por defecto, migración idempotente y tests antes de retirar `LlmConfig` o IPC antiguos.
**Estado:** schema runtime v1, mirrors legacy↔runtime, redacción por origen y reconciliación MCP están probados; no se retiraron los campos/IPC anteriores.
**Se revisaría si:** se acuerda una versión mayor con migración de datos y rollback explícitos.

## 2026-07-20 — Configuración no equivale a enforcement

**Por qué:** guardar un modo Safety o un servidor MCP no demuestra que exista sandbox, lifecycle o permiso efectivo. La UI y los documentos deben distinguir estado configurado de capacidad ejecutable.
**Se revisaría si:** el worker verifica y publica el perfil efectivo; entonces la UI puede mostrar enforcement observado, nunca inferido del valor guardado.

## 2026-07-20 — Un proveedor solo cierra con terminal de texto conocido

**Por qué:** aceptar texto junto a `max_tokens`, `tool_use/tool_calls`, filtros, una razón desconocida o un stream cortado puede presentar trabajo parcial como terminado. Anthropic, OpenAI-compatible, Gemini y Codex fallan cerrados ante terminales no manejados; los locales compatibles pueden omitir `finish_reason` solo en la excepción explícita de compatibilidad.
**Se revisaría si:** el runtime implementa el protocolo nativo de tools/stream de ese proveedor; el nuevo terminal se añade con tests de conversación y nunca como fallback silencioso.

## 2026-07-20 — Stores internos y archivos de política no heredan trust amplio

**Por qué:** `.codemycode` contiene DB/checkpoints/configuración operativa y no debe ser manipulable por tools genéricas. Secretos, `.git`, `AGENTS.md`, `CLAUDE.md` y directorios de agentes/política tampoco deben autoaprobarse ni heredar una regla recordada del workspace.
**Estado:** `.codemycode` se bloquea; targets sensibles se auditan redactados; política exige aprobación fresca. CapabilityFS/handles no-follow siguen pendientes para cerrar TOCTOU/hardlinks.
**Se revisaría si:** existe una tool tipada y transaccional para una mutación interna concreta, con schema, rollback y permiso propios.

## 2026-07-20 — Revisión obligatoria requiere integración aislada (objetivo)

**Por qué:** el `ReviewGate` actual valida reportes, pero un hijo ya pudo modificar el workspace compartido. Para que `accept` sea una frontera real, cada escritor necesita lease/worktree o checkpoint propio, diff/evidencia y apply solo después del veredicto; `retry/escalate` debe descartar o inmovilizar efectos.
**Se revisaría si:** una operación es local, determinista y reversible; aun así su efecto y rollback deben quedar auditados.

## 2026-07-20 — La ruta y Safety pertenecen al chat (objetivo aprobado)

**Por qué:** distintos chats deben poder usar proveedores, modelos y autorizaciones diferentes sin mutar un ajuste global. El principal y los hijos sin override heredan la ruta del chat; solo los hijos personalizados sustituyen proveedor/modelo. Cada ejecución toma una instantánea versionada para evitar cambios a mitad de turno.
**Se revisaría si:** el producto adopta sesiones con múltiples rutas simultáneas; aun así la elección debe quedar versionada por ejecución y no volver a ser global.

## 2026-07-20 — Descubrimiento remoto más catálogo manual (objetivo aprobado)

**Por qué:** OpenAI, OpenRouter, Anthropic, Gemini y servidores OpenAI-compatible publican listados que pueden cambiar. La aplicación los consulta desde el host y los combina con IDs manuales, sin filtrar credenciales ni reemplazar selecciones retiradas silenciosamente. Codex OAuth queda manual hasta contar con un endpoint público estable.
**Se revisaría si:** un proveedor publica otro contrato versionado; se añade al adaptador de catálogo sin acoplar la UI al formato nativo.

## 2026-07-20 — Ramas de conversación y ramas Git son conceptos distintos (objetivo aprobado)

**Por qué:** volver en el historial de mensajes no restaura por sí solo código ni documentación. Fork, aceptación y rewind de efectos usarán ramas y commits Git locales reales, con comprobación de árbol limpio y sin descartar cambios sin consentimiento.
**Se revisaría si:** un backend de control de versiones distinto ofrece las mismas garantías transaccionales y auditables.
