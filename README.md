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

![Configuracion global de proveedor y modelo](./imagen1.png)

## Caracteristicas principales

- Aplicacion desktop construida con Tauri 2, React 19, TypeScript y Rust.
- Seleccion de proyectos locales y persistencia por workspace.
- Chats por proyecto con historial, renombrado, eliminacion y reutilizacion de prompts.
- Modo `Replace` para continuar una conversacion y modo `Fork` para crear ramas de historial desde un punto anterior.
- Orquestacion multiagente con jerarquia visible: CEO, CTO, CPO, CMO, Tech Lead, developers, QA, SEO y soporte.
- Ruteo en cascada para que las tareas tecnicas bajen hacia el agente que realmente debe implementar.
- Herramientas internas para listar, leer, buscar, crear, editar, escribir, anexar archivos y ejecutar comandos dentro del workspace.
- Aprobacion explicita antes de escrituras o comandos de shell, con opcion de recordar decisiones.
- Panel derecho con cascada activa, contadores por agente, llamadas de herramientas, logs y presupuesto de tokens.
- Soporte para ChatGPT Codex OAuth y otros proveedores configurables desde la aplicacion.
- Registro local de memoria, skills del proyecto y reglas de permisos.
- Snapshots/checkpoints para restaurar turnos y archivos del workspace.
- Scripts de build, smoke test E2E de Tauri y validacion de release.

## Flujo de trabajo

1. Selecciona una carpeta de proyecto con **Open project**.
2. Crea o abre un chat del proyecto.
3. Configura el proveedor LLM y modelo desde **Global Settings**.
4. Escribe una tarea concreta, por ejemplo: "mejora el hero y ejecuta el build".
5. CodeMyCode activa el CEO y delega hacia los agentes necesarios.
6. Los agentes inspeccionan archivos, solicitan cambios mediante herramientas y piden aprobacion cuando corresponde.
7. El panel derecho muestra la cascada activa, herramientas usadas, logs y consumo de tokens.
8. El resultado final debe incluir archivos modificados, evidencia, bloqueos y siguiente accion.

![Cascada de agentes en ejecucion](./imagen02.png)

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

- Lecturas como `read_file`, `list_files`, `grep` y `glob` pueden ejecutarse para inspeccion.
- Escrituras como `edit_file`, `write_file`, `append_file`, `create_file` y `create_dir` requieren aprobacion.
- Comandos de shell con `run_command` requieren aprobacion.
- Las aprobaciones muestran un preview o diff antes de ejecutar.
- El usuario puede recordar una decision para evitar repetir confirmaciones equivalentes.
- Las rutas se validan para evitar operaciones fuera del workspace seleccionado.

![Aprobacion de herramienta antes de ejecutar comando](./imagen03.png)

## Configuracion LLM

Desde **Global Settings** se puede elegir proveedor y modelo. La captura superior muestra el flujo con ChatGPT Codex OAuth y seleccion de modelo Codex.

La configuracion se guarda localmente y la aplicacion evita exponer secretos completos en la interfaz o en archivos de configuracion visibles. Para desarrollo local, revisa tambien las opciones disponibles en el panel de settings de la app.

## Estructura del proyecto

```text
CodeMyCode/
  agents/                  Definicion e instrucciones de la red de agentes
  scripts/                 Validaciones, E2E smoke test e icon tooling
  src/                     Frontend React
  src-tauri/               Backend Rust/Tauri
  src-tauri/src/agent/     Motor de agentes, parser y herramientas
  src-tauri/src/db.rs      Persistencia local de chats, memoria, herramientas y permisos
  src-tauri/src/llm.rs     Integracion con proveedores LLM
  src-tauri/src/snapshot.rs Snapshots y restauracion de archivos
```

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

El proyecto ya cuenta con el flujo principal de escritorio, red de agentes, herramientas de workspace, aprobaciones, snapshots, builds y validaciones locales. Las areas mas importantes para seguir endureciendo son pruebas E2E mas profundas sobre la app Tauri real, firma/notarizacion de release con certificados Developer ID y refinamiento continuo de prompts por rol.
