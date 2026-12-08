# CodeMyCode

CodeMyCode es una aplicacion de escritorio para ejecutar tareas de desarrollo sobre una carpeta local usando una red de agentes especializados. El usuario selecciona un proyecto, escribe una instruccion y la aplicacion coordina agentes como CEO, CTO, Tech Lead, Frontend Developer, QA, CPO, SEO y otros roles para inspeccionar, modificar y validar archivos reales del workspace.

El objetivo del proyecto es convertir una solicitud de alto nivel en trabajo verificable: lectura de archivos, delegacion por rol, cambios controlados, aprobacion de herramientas, evidencias de build/test y reporte final.

## Compilado y distribucion

El build local de macOS se genera con Tauri en:

```text
src-tauri/target/release/bundle/macos/CodeMyCode.app
```

Para crear un archivo compartible desde ese bundle:

```bash
ditto --norsrc -c -k --keepParent src-tauri/target/release/bundle/macos/CodeMyCode.app CodeMyCode-macos.zip
```

Para una descarga publica, publica ese ZIP o el bundle firmado/notarizado en GitHub Releases. El repositorio no versiona una carpeta `downloads/` porque es un artefacto generado.

> Las capturas existentes en `docs/assets/screenshots/` corresponden a la interfaz anterior a la configuración multi‑proveedor de fase 1 y se conservan solo como referencia histórica.

## Caracteristicas principales

- Aplicacion desktop construida con Tauri 2, React 19, TypeScript y Rust.
- Seleccion de proyectos locales y persistencia por workspace.
- Chats por proyecto con historial, renombrado, eliminacion y reutilizacion de prompts.
- Modo `Replace` para continuar una conversacion y modo `Fork` para crear ramas de historial desde un punto anterior.
- Orquestacion multiagente con jerarquia visible: CEO, CTO, CPO, CMO, Tech Lead, developers, QA, SEO y soporte.
- Ruteo en cascada para que las tareas tecnicas bajen hacia el agente que realmente debe implementar.
- Herramientas internas para listar, leer, buscar, crear, editar, escribir, anexar archivos y ejecutar comandos dentro del workspace.
- Mediación de escrituras y shell mediante aprobación, reglas recordadas o trust de sesión, con excepciones duras para stores, secretos y política.
- Panel derecho con cascada activa, contadores por agente, llamadas de herramientas, logs y presupuesto de tokens.
- Conexiones simultáneas para OpenAI, OpenRouter, Gemini, Anthropic, ChatGPT Codex OAuth y servidores OpenAI-compatible locales/remotos.
- Ruta primaria, fallbacks, modelo y budgets configurables por rol; el tracker muestra la ruta y los veredictos de revisión observados.
- Revisión superior estructural de cada subagente; Caveman es interno y la salida final del CEO se proyecta en lenguaje natural.
- Catálogo incorporado de `context7` y `chrome-devtools`, siempre presente y deshabilitable; su ejecución MCP aún no está activa.
- Registro local de memoria, skills del proyecto y reglas de permisos.
- Snapshots/checkpoints para restaurar turnos y archivos del workspace.
- Scripts de build, smoke test E2E de Tauri y validacion de release.

## Flujo de trabajo

1. Selecciona una carpeta de proyecto con **Open project**.
2. Crea o abre un chat del proyecto.
3. En **Settings**, configura conexiones y luego asigna rutas/modelos/budgets globales o por agente. Los tabs MCP y Safety muestran configuración; todavía no equivalen a lifecycle ni sandbox operativo.
4. Escribe una tarea concreta, por ejemplo: "mejora el hero y ejecuta el build".
5. CodeMyCode activa el CEO y delega hacia los agentes necesarios.
6. Los agentes inspeccionan archivos, solicitan cambios mediante herramientas y piden aprobacion cuando corresponde.
7. El panel derecho muestra la cascada activa, herramientas usadas, logs y consumo de tokens.
8. El resultado final debe incluir archivos modificados, evidencia, bloqueos y siguiente accion.

## Red de agentes

La red base se define en `agents/AGENTS_INDEX.md`. Cada agente tiene su carpeta con `AGENT.md` e instrucciones propias.

Agentes principales:

- `ceo`: coordina la solicitud del usuario y entrega el reporte final.
- `cto`: decide ruta tecnica, calidad y riesgos.
- `tech-lead`: coordina implementacion y asigna developers.
- `frontend-developer`, `backend-developer`, `fullstack-developer`, `mobile-developer`: implementan cambios reales.
- `qa-engineer` y `qa-automation-engineer`: revisan validacion y regresiones.
- `cpo`, `product-manager`, `ux-designer`, `ui-designer`, `technical-writer`: cubren producto, UX, UI y documentacion.
- `cmo` y `seo-specialist`: cubren marketing, SEO y crecimiento.

Para tareas que piden modificar archivos, el flujo tecnico esperado es:

```text
CEO -> CTO -> Tech Lead -> Developer especializado
```

La aplicacion valida que un agente implementador no cierre una tarea de cambios sin haber usado una herramienta de escritura real como `edit_file`, `write_file`, `append_file`, `create_file` o `create_dir`.

## Seguridad y aprobaciones

CodeMyCode trabaja sobre carpetas reales del sistema, por eso separa herramientas de lectura y herramientas de riesgo.

- Lecturas como `read_file`, `list_files`, `grep` y `glob` pueden inspeccionar el workspace, salvo nombres sensibles y rutas no válidas.
- Escrituras como `edit_file`, `write_file`, `append_file`, `create_file` y `create_dir` se median por aprobación/regla o trust de sesión; targets sensibles y de política siempre exigen decisión fresca.
- Comandos de shell con `run_command` requieren aprobacion.
- Las aprobaciones muestran un preview o diff antes de ejecutar.
- El usuario puede recordar una decisión ordinaria; secretos, `.git` y archivos/directorios de política no usan permisos recordados.
- El host canonicaliza el workspace seleccionado, rechaza IPC hacia otro proyecto y no sigue symlinks en el explorador ni en skills.
- Writes de secretos se registran redactados; `.codemycode` está reservado y archivos de política (`AGENTS.md`, `CLAUDE.md`, `agents/`, `.git`) no se autoaprueban.
- El shell legacy sigue ejecutándose en el host con aprobación. No debe confundirse con sandbox: faltan worker, timeout/kill de grupo y cuota de output.

## Configuracion LLM

Desde **Settings → Connections** pueden coexistir varios proveedores. **Agents** define la ruta primaria, fallbacks, modelo y límites de cada rol; OAuth Codex cambia credenciales, no las rutas guardadas. Anthropic usa la Messages API pública de texto y los servidores custom usan el contrato OpenAI-compatible.

La configuración no guarda secretos en `config.json`; en macOS se usa Keychain y el IPC muestra placeholders. La persistencia Keychain+archivo todavía no es una transacción atómica y fuera de macOS falta un keyring portable.

## Estructura del proyecto

```text
CodeMyCode/
  agents/                  Definicion e instrucciones de la red de agentes
  docs/                    Arquitectura, investigacion y activos documentales
  scripts/                 Validaciones, E2E smoke test e icon tooling
  src/                     Frontend React
  src-tauri/               Backend Rust/Tauri
  src-tauri/src/agent/     Motor de agentes, parser y herramientas
  src-tauri/src/db.rs      Persistencia local de chats, memoria, herramientas y permisos
  src-tauri/src/llm.rs     Integracion con proveedores LLM
  src-tauri/src/snapshot.rs Snapshots y restauracion de archivos
```

## Investigacion y decisiones

La fotografia tecnica del proyecto, los analisis comparativos y las recomendaciones para la siguiente etapa se mantienen en [`docs/research/`](./docs/research/README.md). El diagrama completo de la red de agentes esta disponible en [`docs/assets/diagrams/agent-flow.svg`](./docs/assets/diagrams/agent-flow.svg).

## Requisitos de desarrollo

- macOS para generar y probar el bundle `.app`.
- Node.js compatible con Vite 7.
- Rust estable.
- Tauri CLI disponible via `@tauri-apps/cli`.
- Dependencias instaladas con `npm install`.

## Comandos utiles

Instalar dependencias:

```bash
npm install
```

Ejecutar frontend en modo desarrollo:

```bash
npm run dev
```

Ejecutar la app Tauri en desarrollo:

```bash
npm run tauri -- dev
```

Build web:

```bash
npm run build
```

Tests Rust:

```bash
cd src-tauri
cargo test
```

Build de aplicacion macOS:

```bash
npm run tauri -- build --bundles app
```

Ruta esperada del bundle macOS:

```text
src-tauri/target/release/bundle/macos/CodeMyCode.app
```

Smoke test E2E de Tauri:

```bash
npm run e2e:tauri
```

Validacion de release:

```bash
npm run release:check
```

Validacion de release con firma requerida:

```bash
npm run release:signed
```

## Reportes esperados de agentes

Los reportes finales deben ser verificables y usar esta forma:

```text
status: done|blocked|needs_review
summary: <resultado concreto>
changed_files: <none|archivos modificados>
inspected_files: <none|archivos revisados>
evidence: <builds, tests, herramientas o validacion realizada>
blockers: <none|bloqueo especifico>
next: <none|siguiente accion>
```

Un agente no debe decir que cambio archivos si no existe una herramienta de escritura ejecutada correctamente durante el turno.

## Estado actual

La fase base ya entrega configuración multi‑proveedor, routing/modelo/budgets por rol, Anthropic texto/local compatible, revisión superior visible, contexto inicial acotado, Caveman interno, MCP incorporados configurables y defensas adicionales de workspace/secretos. La suite actual tiene 110 pruebas Rust y el build web pasa.

Todavía no están operativos los run IDs por instancia, steering mientras el principal espera, cancelación/reasignación individual, integración aislada antes del review, journal/recovery, ContextBroker docs‑first, sandbox/ProcessManager, lifecycle MCP ni voz. El estado y las dependencias se mantienen en [`docs/planes/README.md`](./docs/planes/README.md); no son toggles ocultos.
