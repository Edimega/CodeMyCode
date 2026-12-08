# Comparativa y hoja de ruta recomendada

## Conclusion

CodeMyCode no necesita convertirse en OpenCode, Grok Build ni en la reconstruccion estudiada en `other-code`. Su oportunidad es combinar las mejores fronteras tecnicas de esas referencias con su diferencial actual: una aplicacion desktop visual para coordinar agentes especializados, entender que estan haciendo y revisar cambios.

La direccion recomendada es:

- **OpenCode** como referencia de protocolo, coordinacion por sesion, persistencia incremental, aprobaciones concurrentes y tool registry.
- **Grok Build** como referencia de worker, process manager, ACP, capability modes y enforcement del sistema operativo, corrigiendo sus defaults fail-open.
- **`other-code`** solo como referencia conceptual para validacion de rutas/symlinks, orquestacion de tools, worktrees, compactacion y OAuth; nunca como fuente de codigo mientras su procedencia no sea verificable.
- **CodeMyCode** como fuente de producto: Tauri/Rust, jerarquia visual, ramas, checkpoints y auditoria local.

Antes de añadir nuevas tools, proveedores, plugins o mas roles, deben quedar resueltos workspace, aislamiento, estado tipado, concurrencia y recuperacion. Esas son dependencias de arquitectura, no mejoras opcionales.

## Comparacion ejecutiva

| Dimension | CodeMyCode actual | OpenCode | Grok Build | `other-code` | Decision |
| --- | --- | --- | --- | --- | --- |
| Producto | Desktop Tauri, jerarquia visual | Plataforma CLI/TUI/web/Electron/SDK | TUI/headless/ACP | CLI React-Ink reconstruida | Mantener el foco desktop visual. |
| Runtime | Rust dentro del proceso Tauri | Runtime/servidor separado por contrato | Agent/shell/tools separados | QueryEngine por conversacion | Extraer runtime y workers sin cambiar Tauri. |
| Tool calls | JSON/directivas en texto | Nativos, schema y lifecycle | ToolBridge tipado | Zod y uniones discriminadas | Sustituir inferencia textual por contratos. |
| Sesiones | Chat/branch/turn/activation en SQLite | Coordinador y sesiones padre/hija | Journal y sesiones hijas | Engine y transcript por conversacion | Un run durable por sesion/activacion. |
| Permisos | Reglas + una aprobacion global | Cola por request/sesion | Pipeline deny/ask/allow | Reglas y hooks por tool | Cola correlacionada y capacidades efectivas. |
| Sandbox | No hay aislamiento de kernel | Parser/permisos; no sandbox fuerte | Landlock/Seatbelt opcional | Adapter, desactivado por defecto | Worker sandboxed y fail-closed. |
| Rutas | Containment incompleto | Proyecto/directory/worktree | Workspace + policy | Ancestro real + symlinks | WorkspaceHandle basado en capacidades. |
| Shell | `sh -c`, salida completa, sin timeout fuerte | Parser, timeout, truncamiento | Process manager/background/kill | Analisis por capas | Process manager con limites y sandbox. |
| Concurrencia | Secuencial interna; chats pueden chocar | Lock/coordinador por sesion | Tools concurrentes con locks | Lecturas paralelas, mutaciones seriales | Scheduler por workspace/archivo. |
| Snapshots | Copia before/after hasta 100 MiB | Git interno deduplicado | Rewind/eventos/worktrees | Journal de archivos tocados | Git/journal + retencion; no copias completas. |
| UI state | Gran `App.tsx`, eventos directos | Stores, reconnect, reconcile | Dashboard de estados | Progress separado de transcript | Bus tipado y stores por dominio. |
| Extensiones | Skills/instrucciones locales | MCP, LSP, plugins, muchos providers | MCP, skills, hooks, monitores | MCP/plugins amplios | Posponer hasta cerrar seguridad. |
| Licencia | No hay `LICENSE` raiz | MIT | Apache-2.0 + notices | No verificable | Definir licencia; ideas, no copia por ahora. |

## Arquitectura objetivo

```mermaid
flowchart LR
    UI["React UI"] -->|"comandos/eventos tipados"| HOST["Tauri host"]
    HOST --> API["Runtime facade"]
    API --> SCH["Scheduler por workspace/sesion"]
    SCH --> W1["Worker de sesion"]
    SCH --> W2["Worker de subagente"]
    W1 --> LOOP["Agent loop tipado"]
    W2 --> LOOP
    LOOP --> REG["Tool registry"]
    REG --> POL["Policy engine"]
    POL --> SB["Sandbox del SO"]
    SB --> FS["Workspace / Git worktree"]
    SB --> PROC["Process manager"]
    LOOP --> LLM["Provider adapter"]
    API --> DB["SQLite + event journal"]
    FS --> SNAP["Snapshots/diffs + GC"]
    DB --> UI
```

### Limites de confianza

1. La WebView no suministra rutas autoritativas; solo IDs emitidos por backend.
2. Tauri no ejecuta directamente shell generado por el modelo.
3. Cada worker recibe una raiz, capabilities, red, cuota y deadline.
4. Policy decide; sandbox y APIs de filesystem hacen cumplir.
5. Worktree aisla cambios concurrentes, pero no sustituye sandbox.
6. SQLite/event journal es fuente durable; eventos de UI son una proyeccion recuperable.

## Modelo de dominio minimo

La primera refactorizacion debe introducir lenguaje comun, aun sin cambiar toda la UI:

| Entidad | Responsabilidad |
| --- | --- |
| `Project` | Identidad durable independiente de una ruta. |
| `Workspace` | Raiz canonicalizada, trust, Git y policy. |
| `Session` | Conversacion o activacion hija con contexto propio. |
| `Run` | Ejecucion admitida de un prompt. |
| `AgentDefinition` | Rol, prompt, modelo y version; no concede acceso por si solo. |
| `CapabilityProfile` | Analyze, Plan, Build u otro conjunto tecnico de permisos. |
| `ToolCall` | Solicitud tipada y correlacionada. |
| `ApprovalRequest` | Decision `once/always/reject` ligada a call/session/workspace. |
| `Artifact` | Output, diff o log grande fuera del transcript. |
| `Snapshot` | Version de archivos asociada atomicamente a un punto del timeline. |

Separar `AgentDefinition` de `CapabilityProfile` es esencial. Un “CTO” puede analizar o construir segun la tarea; su cargo no debe saltarse la politica.

## Modos operativos

| Modo | Lectura workspace | Escritura | Shell | Red | Subagentes |
| --- | --- | --- | --- | --- | --- |
| Analyze | Permitida con deny de secretos | Denegada | Denegado o allowlist read-only real | Denegada por defecto | Solo Analyze |
| Plan | Igual a Analyze | Solo artefacto de plan dedicado | Denegado | Denegada por defecto | Solo Analyze/Plan |
| Build | Permitida segun policy | Workspace/worktree | Ask/allow por capacidad + sandbox | Ask/allowlist | Perfil igual o mas restrictivo |

Estas restricciones se aplican en tool registry, shell, filesystem y spawn de hijos. No basta ocultar botones o negar solo FileEdit: Grok Build documenta por que Bash y subagentes pueden convertirse en escapes de un plan mode parcial.

## Decisiones Adopt / Adapt / Avoid

### Adoptar

1. **IDs y lifecycle tipados.** Un estado terminal procede del runtime, no del texto del modelo.
2. **Coordinador por sesion y scheduler por workspace.** Evita loops duplicados y mutaciones intercaladas.
3. **Aprobaciones concurrentes.** Cada solicitud se identifica globalmente y puede reconciliarse tras reconexion.
4. **Tool registry.** Schema, capabilities, riesgo, cancelacion, timeout, output y concurrency key.
5. **Worker separado.** Reduce el radio de impacto del shell y permite sandbox irreversible sin romper Tauri.
6. **Sandbox del SO.** Perfil workspace seguro por defecto y fail-closed.
7. **Sesiones padre/hija.** Conservan la jerarquia de producto con estado tecnico uniforme.
8. **SQLite + journal.** Modelo consultable y recuperacion append-only.
9. **Worktrees y locks.** Aislamiento de escritores y deteccion de conflictos.
10. **Artefactos.** Outputs/diffs grandes fuera del transcript y del prompt.
11. **CI adversarial.** Rutas, symlinks, shell, recovery, concurrency y E2E.

### Adaptar

1. **ACP.** Empezar por un protocolo local versionado compatible conceptualmente; adoptar el estandar completo cuando existan otros clientes reales.
2. **Snapshots Git.** Probarlos contra proyectos sin Git, ignorados y archivos grandes; combinar con journal.
3. **Paralelismo.** Habilitarlo solo para lecturas o worktrees separados hasta tener merge/conflict UX.
4. **Jerarquia de agentes.** Conservar la visualizacion, pero hacer dinamicos contratos y capabilities. Validar si los mas de veinte roles fijos aportan valor o ruido.
5. **Memoria.** Mantenerla global al proyecto solo si se explicita que no se revierte con ramas; agregar procedencia y TTL.
6. **MCP/plugins.** Namespacing, trust, scopes y version pin; despues del sandbox.
7. **Observabilidad.** Metricas sin prompts, argumentos ni secretos por defecto; contenido solo con opt-in.

### Evitar

1. Reescribir el producto en el stack de otra referencia.
2. Copiar monorepos de 32 paquetes/79 crates antes de estabilizar interfaces.
3. Tratar aprobaciones, parsers de shell o worktrees como sandbox.
4. Sandbox apagado o que falle abierto.
5. Reglas shell por prefijo aplicadas a toda una cadena.
6. Rutas evaluadas sin canonicalizacion, symlinks y revalidacion.
7. Configuracion, hooks o plugins del proyecto sin trust prompt.
8. Agregar MCP, web, plugins o mas proveedores antes de asegurar el core.
9. Copiar codigo de `other-code` sin procedencia.
10. Cambiar Tauri por Electron o la UI visual por una TUI sin una necesidad de producto.

## Hoja de ruta por fases

Las fases son dependientes. Cada una incluye una condicion de salida; no debe iniciarse la siguiente solo porque el codigo “parece funcionar”.

### Fase 0: decisiones y guardrails

Objetivo: cerrar decisiones que condicionan toda la implementacion.

- Definir licencia del proyecto y politica de terceros/NOTICE.
- Escribir threat model: usuario, WebView, workspace no confiable, prompt injection, proceso hijo y proveedor.
- Aprobar los modos Analyze/Plan/Build y sus capabilities.
- Decidir soporte minimo macOS/Linux/Windows y comportamiento si no hay sandbox.
- Definir si Git sera requerido para concurrencia mutante o si existe fallback con lock.
- Fijar Node/Rust y crear CI basica del estado actual.
- Convertir los riesgos CMC-01..12 en issues/ADRs con responsable y criterio de aceptacion.

**Salida:** ADRs aprobados, matriz de capacidades y threat model versionados; CI reproduce build/test sin cambios funcionales.

### Fase 1: nucleo tipado y autoridad de workspace

Objetivo: eliminar ambiguedad antes de mover procesos.

- Introducir `ProjectId`/`WorkspaceId`; canonicalizar una vez en backend.
- Reemplazar `workspace_path` de comandos normales por IDs.
- Crear API de filesystem basada en raiz; rechazar absolutos/`..` y definir symlinks.
- Introducir `Run`, `ToolCall`, `ToolResult` y maquina de estados.
- Implementar cola de approvals por call/session/workspace.
- Scheduler con lock de mutacion por workspace y concurrency key por archivo.
- Aplicar capability profiles a tools y subagentes.
- Activar WAL, `busy_timeout`, foreign keys, migraciones y recovery de `running`.

**Salida:** ningun comando puede seleccionar otra raiz desde la WebView; dos chats no sobrescriben approvals ni mutan el mismo workspace simultaneamente; estados se verifican sin parsear texto.

### Fase 2: worker y seguridad de ejecucion

Objetivo: convertir permisos en enforcement real.

- Mover tools y shell de riesgo a un worker separado.
- Implementar protocolo local versionado y heartbeat.
- Añadir process manager: streaming, timeout, byte limits, process groups y SIGTERM/SIGKILL equivalente.
- Aplicar sandbox por plataforma con perfil workspace por defecto.
- Fallar cerrado cuando el perfil solicitado no pueda instalarse.
- Separar permisos de filesystem y red.
- Denegar secretos y areas sensibles por defecto.
- Evaluar segmentos shell; rechazar sintaxis no comprendida.
- Trust prompt antes de instrucciones/hooks/config del proyecto.

**Salida:** una suite adversarial demuestra que traversal, symlink, comandos encadenados, procesos huerfanos, secrets y falta de sandbox no escapan de la policy.

### Fase 3: persistencia, timeline y concurrencia

Objetivo: que conversacion y filesystem formen una historia coherente y recuperable.

- Journal append-only correlacionado con proyecciones SQLite.
- Persistir cada tool lifecycle y artefacto.
- Evaluar Git object store o journal de archivos frente a checkpoints completos.
- Añadir retencion, cuotas, exclusions y GC.
- Hacer fork/rewind/restore atomicos con diff, confirmacion y rollback.
- Exponer selector de ramas y estado de worktree.
- Worktree por escritor paralelo; aplicar/mergear mediante flujo explicito.
- Recuperar runs interrumpidos despues de crash.

**Salida:** kill/restart no pierde ni inventa estados; rewind deja chat y archivos en el mismo punto; el disco permanece dentro de cuota.

### Fase 4: runtime jerarquico y experiencia visual

Objetivo: hacer de la organizacion de agentes una ventaja verificable.

- Cada activacion se vuelve sesion hija navegable.
- Contratos de entrada/salida y budgets por rol.
- Sintesis obligatoria del padre con evidencias y estado agregado.
- Paralelismo de investigaciones y escritores aislados.
- Reanudacion de hijos y background tasks observables.
- Dividir `App.tsx` en facade/stores/timeline/approvals/checkpoints/settings.
- Cola de approvals, estados `needs_input/working/blocked/idle` y recovery UI.
- Accesibilidad, teclado, responsive y confirmaciones destructivas.

**Salida:** el usuario puede entender que hizo cada agente, que esta esperando, en que worktree trabajo y como aplicar o descartar su resultado.

### Fase 5: extensibilidad y distribucion

Objetivo: ampliar superficie solo sobre una base confinada.

- MCP con namespacing, scopes, schema, timeout y revocacion.
- LSP y tools adicionales mediante el registry.
- Plugins firmados/pinneados y trust explicito, si existe necesidad real.
- Mas proveedores con contratos y recovery uniformes.
- E2E con LLM simulado y matrices macOS/Linux/Windows.
- Firma, notarizacion, checksums, SBOM y updater seguro.
- Politica de privacidad, exportacion y borrado de datos.

**Salida:** una extension no puede ampliar capacidades sin declararlas y la distribucion es reproducible/verificable.

## Orden tecnico de los primeros cambios

Cuando se autorice implementacion, los primeros slices deben ser pequeños y reversibles:

1. `WorkspaceId` + rutas canonicalizadas + tests.
2. Approval IDs globales y cola por sesion.
3. `ToolResult` tipado sin cambiar aun todas las tools.
4. Estados `Run` durables y recovery tras arranque.
5. Lock de mutacion por workspace.
6. Process manager acotado.
7. Worker/sandbox.

No es recomendable empezar por rediseñar la UI, añadir agentes paralelos o integrar MCP; esas funciones dependen de este orden.

## Matriz de riesgos y referencias

| Riesgo CodeMyCode | Referencia mas util | Respuesta propuesta |
| --- | --- | --- |
| CMC-01/02 workspace y rutas | OpenCode + `other-code` | IDs backend, raiz por capacidades, symlink/TOCTOU tests. |
| CMC-03 shell | Grok Build | Worker, process manager, sandbox fail-closed. |
| CMC-04 concurrencia | OpenCode + Grok Build | Coordinador, approvals por ID, scheduler/locks/worktrees. |
| CMC-05 snapshots | OpenCode + Grok + `other-code` | Git/journal, artefactos, cuotas y GC. |
| CMC-06 modos | Agentes OpenCode + limits Grok | Capability profiles transversales. |
| CMC-07/09 estado textual | Las tres referencias | Tool/run contracts y completion requirements. |
| CMC-08 timeline | Sesiones/event stores | Operacion atomica chat + filesystem. |
| CMC-10 OAuth | `other-code` conceptual | Refresh single-flight, lock y keyring multiplataforma. |
| CMC-11 trust/secretos | Grok + OpenCode | Trust prompt, deny sensible y data egress visible. |
| CMC-12 UI | OpenCode app + dashboard Grok | Stores, reconciliacion, cola y estados explicitos. |

## Pruebas de aceptacion imprescindibles

### Workspace y filesystem

- Ruta absoluta, `..`, symlink intermedio, symlink colgante y cambio TOCTOU.
- Archivo inexistente cuyo ancestro resuelve fuera de la raiz.
- Restore con fallo a mitad sin dejar estado parcial.
- Dos sesiones escribiendo el mismo archivo.

### Shell y sandbox

- Cadenas `&&`, `||`, pipes, redirecciones, subshells y wrappers `bash -c`.
- Comando no parseable: debe preguntar o denegar, nunca auto-allow.
- Timeout con nietos y procesos que ignoran SIGTERM.
- Output ilimitado y binary output.
- Lectura de `.env`, llaves y archivos fuera del workspace.
- Sandbox no disponible: debe fallar segun el ADR, no continuar silenciosamente.

### Sesiones y UI

- Dos approvals simultaneas en chats distintos.
- Cancelacion durante LLM, approval, tool y compactacion.
- Crash en cada transicion durable y recovery al reiniciar.
- Evento perdido/reordenado y reconciliacion desde backend.
- Fork, rewind y restore con rama activa distinta.
- Hijo blocked/failed sin convertir al padre en `done`.

## Decisiones pendientes para el equipo

La investigacion permite recomendar, pero estas decisiones requieren acuerdo de producto/ingenieria:

1. ¿CodeMyCode sera local-only en la siguiente etapa o necesita un runtime remoto?
2. ¿Que plataformas deben tener sandbox garantizado para considerar una release soportada?
3. ¿Git/worktrees seran requisito para agentes escritores paralelos?
4. ¿Que jerarquia visible aporta valor: roles fijos, plantillas dinamicas o ambas?
5. ¿Que politica de red y proveedores corresponde a Analyze, Plan y Build?
6. ¿Que licencia tendra CodeMyCode y que politica de codigo de terceros se permitira?

Hasta cerrar estas preguntas, es seguro avanzar en documentacion, tests y contratos internos; no lo es ampliar la autoridad de ejecucion del agente.
