# Índice del proyecto

> Mapa de archivos. Leer esto antes de explorar código. `⛔ no leer entero` indica usar la ficha y los rangos señalados.
> Última sincronización: 2026-07-20. Se excluyen `node_modules/`, `dist/`, `src-tauri/target/` y `.codemycode/`.

## Entrada rápida

- Arquitectura y estado real: [`modulos/runtime-agentes.md`](modulos/runtime-agentes.md).
- Proveedores/modelos: [`modulos/proveedores-llm.md`](modulos/proveedores-llm.md).
- UI: [`modulos/frontend.md`](modulos/frontend.md).
- Datos y checkpoints: [`modulos/persistencia.md`](modulos/persistencia.md).
- Herramientas/permisos: [`modulos/seguridad-herramientas.md`](modulos/seguridad-herramientas.md).
- Definiciones de roles: [`modulos/agentes-configuracion.md`](modulos/agentes-configuracion.md).
- Plan por fases y límites activos: [`planes/README.md`](planes/README.md).
- Síntoma concreto: [`sintomas.md`](sintomas.md). Decisiones vigentes: [`decisiones.md`](decisiones.md).

## Raíz y configuración

### `AGENTS.md` / `CLAUDE.md` — contrato multiagente y adaptador Claude
- **Expone:** reglas de trabajo, contexto, seguridad y verificación · **Depende de:** `docs/`.
- `AGENTS.md` es canónico; `CLAUDE.md` solo lo importa.

### `README.md` / `RELEASE.md` — guía de producto y release
- **Expone:** instalación, uso, capacidades y gates de publicación · **Depende de:** scripts npm y Tauri.
- ~203 / 37 líneas; actualizar si cambia la experiencia pública o el proceso de entrega.

### `package.json` / `vite.config.ts` / `tsconfig*.json` — toolchain web
- **Expone:** scripts npm, Vite React (1420/1421) y TypeScript estricto · **Depende de:** Node, Tauri CLI.
- ~33 / 32 / 25 / 10 líneas.

### `package-lock.json` — resolución npm
- **Expone:** árbol exacto de dependencias · **Depende de:** `package.json`.
- ~2.072 líneas · ⛔ generado — no leer entero; consultar `npm ls` o entradas concretas.

### `.gitignore` / `.vscode/extensions.json` — higiene y editor
- **Expone:** artefactos ignorados y extensión recomendada · **Depende de:** Git/VS Code.
- `.codemycode/`, builds y caches deben permanecer fuera del código fuente.

## Frontend `src/`

### `src/App.tsx` — store y orquestador monolítico de la interfaz
- **Expone:** tipos runtime, IPC Tauri, chats, OAuth, knowledge, aprobaciones, checkpoints y caché operativa · **Depende de:** React/Tauri/componentes.
- 1.856 líneas · ⛔ no leer entero; tipos/defaults 1–332, estado/eventos 333–698, ejecución/config 699–1097, UI/modales 1098–fin.

### `src/components/Sidebar.tsx` — navegación y configuración global
- **Expone:** proyecto/chats y Settings de conexiones, OAuth, perfiles/budgets, MCP y Safety · **Depende de:** tipos/callbacks de `App.tsx`.
- 1.376 líneas · ⛔ no leer entero; tipos/helpers/editor 1–407, componente/drafts 408–849, modal/settings 850–1196, estilos 1197–fin.

### `src/components/ChatWindow.tsx` — conversación y timeline
- **Expone:** Markdown, ramas, replace/fork, input y stop · **Depende de:** estado/callbacks de `App.tsx`.
- ~713 líneas; Markdown 1–221, vista 223–421, estilos 422–fin.

### `src/components/AgentTracker.tsx` — observabilidad de la cascada
- **Expone:** agentes, ruta/modelo, budgets, veredictos de revisión, tools, logs y tokens · **Depende de:** `AgentState`, `TokenStats`, `ToolCallRecord`.
- 642 líneas; componente/tipos 1–278, estilos 279–fin. Estado por rol y efímero hasta fase Supervisor.

### `src/index.css` / `src/main.tsx` / `src/vite-env.d.ts`
- **Expone:** tokens visuales/layout, bootstrap React y tipos Vite · **Depende de:** DOM/Vite.
- ~217 / 11 / 1 líneas.

### `src/assets/codemycode-logo.svg`
- **Expone:** marca vectorial usada por la UI · **Depende de:** render SVG del WebView.
- ⛔ activo visual — inspeccionar como imagen o por nodos concretos, no como contexto general.

## Host Rust `src-tauri/`

### `src-tauri/src/lib.rs` — composición Tauri e IPC
- **Expone:** AppState, config/secretos/OAuth, proyecto, chats, ejecución, timeline, permisos, memoria y skills · **Depende de:** todos los módulos Rust.
- 3.051 líneas · ⛔ no leer entero; config/migración/secretos 1–969, OAuth/helpers 970–1303, IPC config/OAuth/workspace/chats 1304–1536, ejecución 1537–1730, stop/timeline 1731–1975, observabilidad/knowledge 1976–2172, tests 2173–2956, trust/registro 2957–fin.

### `src-tauri/src/runtime_config.rs` — schema runtime v1
- **Expone:** conexiones, rutas, perfiles/budgets por rol, modos, MCP incorporados y validación de endpoints · **Depende de:** `LlmProvider`, reqwest URL y serde.
- 812 líneas; contratos/defaults 1–239, reconciliación/catálogos 240–333, validación de perfil 334–403, endpoints 404–556, tests 557–fin.

### `src-tauri/src/agent/engine.rs` — runtime recursivo y herramientas
- **Expone:** `ExecutionContext`, `run_agent_task`, eventos, delegación, tool loop, aprobaciones y shell · **Depende de:** parser, LLM, DB, Tauri/Tokio.
- 5.081 líneas, >100 KiB · ⛔ no leer entero; estado/eventos 1–391, skills/workspace 392–603, delegación/review/proyección 604–1310, historia/budgets 1311–1433, loop 1434–2036, tools/permisos/filesystem/shell 2037–3952, tests 3953–4985, containment/memoria 4986–fin.

### `src-tauri/src/agent/parser.rs` — carga y compilación de roles
- **Expone:** `AgentMeta`, `AgentConfig`, descubrimiento, índice y `compile_prompt` · **Depende de:** `agents/` y filesystem.
- 463 líneas; tipos/tests 1–145, parsing/carga 146–279, prompt y políticas Caveman/CEO 280–fin.

### `src-tauri/src/llm.rs` — adaptadores de inferencia actuales
- **Expone:** resolución multi-conexión por rol, OpenAI/OpenRouter/Gemini/Codex/Anthropic/local, uso/budgets y SSE Codex · **Depende de:** `runtime_config`, reqwest/serde y mensajes DB.
- 1.951 líneas · ⛔ no leer entero; contratos/routing 1–367, tokens/HTTP/Anthropic+finish reasons 368–663, Codex auth/SSE/body 664–1089, transports 1090–1494, tests 1495–fin.

### `src-tauri/src/db.rs` — store SQLite por workspace
- **Expone:** chats, ramas, turnos, checkpoints, activaciones, tools, permisos y memoria FTS5 · **Depende de:** rusqlite.
- 1.678 líneas · ⛔ no leer entero; tipos/schema 1–428, chats/turnos 429–1053, activaciones/tools/permisos 1054–1315, memoria 1316–1441, tests 1442–fin.

### `src-tauri/src/snapshot.rs` — checkpoints de archivos
- **Expone:** crear, listar, restaurar y borrar snapshots/manifest SHA-256 · **Depende de:** filesystem/serde/sha2.
- 480 líneas; contratos/validación/colección 1–192, create 193–263, restore/list/delete 264–375, tests 376–fin.

### `src-tauri/src/main.rs` / `src-tauri/build.rs`
- **Expone:** entrada binaria y hook de build Tauri · **Depende de:** crate `codemycode_lib`/`tauri_build`.
- ~6 / 3 líneas.

### `src-tauri/Cargo.toml` / `Cargo.lock`
- **Expone:** dependencias y resolución Rust · **Depende de:** Cargo.
- ~31 / 5.700 líneas; `Cargo.lock` ⛔ generado — consultar `cargo tree` o paquete concreto.

### `src-tauri/tauri.conf.json` / `capabilities/default.json`
- **Expone:** ventana, bundle/recursos y capacidades del WebView · **Depende de:** Tauri 2.
- ~38 / 11 líneas; CSP actualmente `null`, riesgo registrado en `sintomas.md`.

### `src-tauri/icons/*`
- **Expone:** iconos generados de bundle para macOS/Windows/Linux · **Depende de:** fuente y scripts de iconos.
- ⛔ binarios/generados — validar con `npm run check:icons`, no leer como texto.

## Roles `agents/`

### `agents/AGENTS_INDEX.md` — grafo canónico de 24 roles
- **Expone:** id, nombre, superior, delegados y carpeta · **Depende de:** subcarpetas de roles.
- ~51 líneas; el título heredado “ReviewForge AI” debe corregirse sin cambiar IDs.

### `agents/<Rol>/AGENT.md` e `instructions/{HEARTBEAT,SOUL,TOOLS}.md`
- **Expone:** misión/ownership/gates, protocolo, conducta y herramientas de cada rol · **Depende de:** parser.
- 24 conjuntos, ~12–49 líneas por archivo; inventario individual y excepciones en [`modulos/agentes-configuracion.md`](modulos/agentes-configuracion.md).

### `agents/CEO/memory/*.md` / `agents/Chief Product Officer/plans/*.md`
- **Expone:** notas y planes históricos · **Depende de:** procesos humanos; el runtime actual no los carga.
- Consultar solo por fecha/plan requerido; no asumir que representan memoria durable activa.

## Scripts

### `scripts/check-icons.mjs` / `generate-icons.mjs`
- **Expone:** hashes y generación macOS de iconos · **Depende de:** Node y utilidades del SO.
- ~51 / 153 líneas.

### `scripts/e2e-tauri-smoke.mjs` / `release-check.mjs`
- **Expone:** smoke del binario y pipeline local de release · **Depende de:** npm/Cargo/Tauri.
- ~74 / 68 líneas.

## Documentación y evidencia

### `docs/sintomas.md` / `docs/decisiones.md`
- **Expone:** rutas rápidas de diagnóstico y decisiones vigentes · **Depende de:** fichas de módulos.
- Deben actualizarse en el mismo cambio que altere causa o arquitectura.

### `docs/modulos/*.md`
- **Expone:** contratos compactos de frontend, runtime, proveedores, datos, seguridad y roles · **Depende de:** archivos fuente señalados.
- Son la entrada preferida antes de abrir código.

### `docs/planes/*.md`
- **Expone:** estado de fases y contratos aprobados para Supervisor, aislamiento, MCP y voz · **Depende de:** investigación y decisiones.
- No confundir diseño aprobado con capacidad operativa; `planes/README.md` es la tabla de estado.

### `docs/research/*.md`
- **Expone:** análisis reproducible de CodeMyCode, OpenCode, other-code, grok-build, limpieza y roadmap · **Depende de:** versiones/fuentes fijadas dentro de cada informe.
- `provider-agent-runtime-2026-07-20.md` sintetiza proveedores, contexto, supervisión, MCP, sandbox y voz; leer el README y solo el estudio necesario.

### `docs/assets/diagrams/agent-flow.svg` / `docs/assets/screenshots/*.png`
- **Expone:** organigrama vigente y capturas históricas anteriores a la UI multi‑proveedor de fase 1 · **Depende de:** estado de UI documentado.
- ⛔ activos visuales — no usar screenshots como evidencia actual hasta recapturarlos; abrir como imagen únicamente cuando la tarea lo requiera.
