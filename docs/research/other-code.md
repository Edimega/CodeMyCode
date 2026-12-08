# `other-code`: procedencia, funcionamiento y patrones aprovechables

## Alcance y cautela de procedencia

Se inspecciono en modo de solo lectura `/Users/edi/Documents/GitHub/other-code/`. La carpeta no contiene `.git`, README, documentacion de arquitectura ni una licencia fuente verificable. Por ello no es posible establecer revision, historial, origen completo ni derechos de reutilizacion.

El contenido reproduce gran parte de una CLI de agente avanzada y se identifica internamente como Claude Code. Hay señales fuertes de reconstruccion o desempaquetado desde artefactos compilados: source maps embebidos, macros de Bun sustituidas por shims, extensiones nativas ausentes, modulos referenciados no incluidos y archivos generados de gran tamaño. Esta conclusion es una inferencia tecnica; la carpeta por si sola no permite atribuir el metodo exacto con el que fue obtenida.

**Decision:** usarla para estudiar comportamiento y limites arquitectonicos. No copiar implementacion literal ni incorporarla al repositorio de CodeMyCode hasta verificar procedencia y licencia.

## Inventario

| Elemento | Observacion |
| --- | --- |
| Proyecto | Node/TypeScript/React/Ink, `other-code@1.0.0`. |
| Entrada | [`src/entrypoints/cli.tsx`](/Users/edi/Documents/GitHub/other-code/src/entrypoints/cli.tsx:28). |
| Configuracion | ES2022, NodeNext, React JSX y `strict: false`. |
| `src` | Aproximadamente 30,5 MiB, 1.917 archivos y 303 directorios. |
| `node_modules` | Aproximadamente 262 MiB. |
| Areas mayores | `utils` 565 archivos, `components` 390, `commands` 208, `tools` 185, `services` 130. |
| Pruebas | No hay suite; el script `test` es un placeholder. |
| Git/licencia | No hay `.git`; el `ISC` generico de `package.json` no acredita el codigo reconstruido. |
| Estado CodeMyCode | `.codemycode/project.db` contiene un chat y una rama, pero cero turnos, mensajes, activaciones, tools o checkpoints. |

Archivos excepcionalmente grandes incluyen `src/screens/REPL.tsx` (896 KiB), `src/main.tsx` (804 KiB), `PromptInput.tsx` (355 KiB) y `ManagePlugins.tsx` (322 KiB). Esto dificulta mantenimiento, revision y pruebas aun si el codigo pudiera compilarse.

Como huella reproducible del corte estudiado:

| Archivo | SHA-256 |
| --- | --- |
| `package.json` | `5c28cab596c26b685904a9683ecf8f56aae877c1d800029c9cdb65ae2afe9cef` |
| `src/main.tsx` | `ad018cfab3cd3d55878176e43cd5facd300ed649d2910070a3fae257604dc407` |
| `src/QueryEngine.ts` | `7df34a6a6d106927403d49e3405dfaf70da37cae5b644b658ebaf0b877988af6` |
| `src/query.ts` | `74e0ce0d86cfd453add8dc1d15ccb6311b02964b8321e3721b8e71fbd87252ce` |
| `src/_shims/globals.cjs` | `c5ef9ab96627da99ee9a3a11c7b94376c1c6d00634555c59338e0f23798c2f91` |

## Salud tecnica

La verificacion estatica no produce un build util:

- TypeScript 6 rechaza inicialmente la configuracion de `baseUrl` deprecada.
- Al omitir esa advertencia aparecen 2.166 lineas de diagnosticos.
- Faltan modulos y extensiones nativas.
- Persisten globals de Bun y tipos reconstruidos incompletos.
- Hay incompatibilidades de runtime React y APIs posteriores al target.

Tambien se encontraron 552 archivos con source maps embebidos y 196 dependencias de macros `bun:bundle`. [`bun-bundle.js`](/Users/edi/Documents/GitHub/other-code/src/_shims/bun-bundle.js:1) sustituye caracteristicas de compilacion, mientras [`native-stubs.js`](/Users/edi/Documents/GitHub/other-code/src/_shims/native-stubs.js:1) convierte extensiones nativas en no-ops o errores.

Por tanto, ejecutar esta carpeta no validaria fielmente el comportamiento del producto del que parece derivar. Los shims pueden cambiar seguridad, secretos, sandbox, busqueda y rendimiento.

## Arquitectura observada

```mermaid
flowchart TD
    CLI["CLI / React-Ink"] --> BOOT["Bootstrap y AppState"]
    BOOT --> QE["QueryEngine por conversacion"]
    QE --> QL["Query loop, presupuesto y contexto"]
    QL --> REG["Registro de herramientas tipadas"]
    REG --> ORC["Orquestacion, permisos y hooks"]
    ORC --> FS["Archivos / Bash / worktrees"]
    ORC --> SUB["Subagentes y tareas background"]
    ORC --> EXT["MCP / plugins / LSP / web"]
    QE --> SES["Sesiones / memoria / resultados"]
```

La carpeta contiene una arquitectura funcionalmente rica, pero fisicamente fragmentada en cientos de modulos reconstruidos y algunos monolitos enormes.

### Arranque

La entrada implementa rutas rapidas para version, system prompt, MCP de navegador, daemons y control remoto. [`main.tsx`](/Users/edi/Documents/GitHub/other-code/src/main.tsx:386) aplaza preferencias, detectores y precarga hasta despues del primer render; las conexiones MCP no deben bloquear el REPL ni el primer turno.

Patron util: arranque incremental con integraciones externas no bloqueantes. Antipatron: mezclar bootstrap, CLI, UI y estado en archivos de cientos de KiB.

## Motor conversacional

[`QueryEngine.ts`](/Users/edi/Documents/GitHub/other-code/src/QueryEngine.ts:130) define un contrato con cwd, tools, MCP, agentes, permisos, historial, modelo/fallback, thinking, abort, maximo de turnos, presupuesto y output estructurado. La instancia es persistente por conversacion y [`submitMessage`](/Users/edi/Documents/GitHub/other-code/src/QueryEngine.ts:209) devuelve un `AsyncGenerator<SDKMessage>`; solo reinicia el estado que pertenece al nuevo turno.

[`query.ts`](/Users/edi/Documents/GitHub/other-code/src/query.ts:396) realiza poda de historial, microcompactacion y compactacion automatica. El presupuesto economico y los turnos maximos se verifican dentro del motor, no en la UI.

Lecciones para CodeMyCode:

- motor independiente del IPC Tauri;
- una instancia/coordinador por chat;
- stream tipado;
- abort controller por turno;
- limites de turnos, tokens, coste, tiempo y tools;
- compactacion como evento durable y auditable.

## Contrato y ejecucion de tools

[`Tool.ts`](/Users/edi/Documents/GitHub/other-code/src/Tool.ts:362) modela cada herramienta con schema Zod, resultado/progreso tipado, clasificacion read-only/destructive/open-world, politica de concurrencia, validacion, permisos, interrupcion y limites de tamaño. Los defaults no asumen que una tool sea segura ni paralelizable.

La orquestacion agrupa lecturas seguras consecutivas para ejecutarlas en paralelo y serializa mutaciones. El executor conserva el orden determinista de resultados, valida inputs antes de permisos y puede abortar herramientas hermanas ante fallos relevantes.

Este patron es mas robusto que inferir el estado desde texto. Para CodeMyCode:

```text
proposed -> validating -> awaiting_approval -> running
         -> completed | denied | blocked | failed | cancelled
```

El progreso de streaming puede ser efimero; las transiciones y el resultado terminal deben persistirse.

## Rutas, symlinks y shell

La implementacion tiene capas separadas para analisis de Bash, permisos, redirecciones, sustituciones, rutas y deteccion conservadora de solo lectura. Limita la cantidad de subcomandos analizados, rechaza grants amplios a un shell desnudo y contempla variables de entorno capaces de secuestrar la resolucion de binarios.

El patron mas valioso esta en filesystem:

1. [`fsOperations.ts`](/Users/edi/Documents/GitHub/other-code/src/utils/fsOperations.ts:200) localiza el ancestro existente mas profundo, incluso ante symlinks vivos o colgantes.
2. Valida ruta original, segmentos intermedios y destino.
3. Para un objetivo inexistente, resuelve el ancestro real antes de comprobar containment.
4. Compara todas las formas resueltas antes de autorizar.

Esto aborda los escapes por `..` y por enlaces dentro del workspace detectados en CodeMyCode. Aun asi, debe combinarse con una API de filesystem basada en capacidades y revalidacion al abrir para reducir TOCTOU.

### Sandbox

[`sandbox-adapter.ts`](/Users/edi/Documents/GitHub/other-code/src/utils/sandbox/sandbox-adapter.ts:172) traduce configuracion de red/filesystem y protege rutas sensibles. Sin embargo, la politica observada deja el sandbox desactivado por defecto y permite continuar sin aislamiento en algunos casos.

No se debe copiar ese default. El orden correcto para CodeMyCode es:

1. autoridad de proyecto solo en backend;
2. resolucion canonica y API de raiz;
3. worker con sandbox fail-closed;
4. red denegada o explicitamente concedida;
5. timeout, process group y limites;
6. parser semantico como defensa adicional.

Portar miles de lineas de parser Bash antes de asegurar el proceso daria una falsa sensacion de seguridad.

## Aislamiento, subagentes y worktrees

[`forkedAgent.ts`](/Users/edi/Documents/GitHub/other-code/src/utils/forkedAgent.ts:252) separa estado compartible de estado aislado: caches inmutables pueden compartirse; conversacion, abort controllers y callbacks mutables se clonan o reemplazan.

[`AgentTool.tsx`](/Users/edi/Documents/GitHub/other-code/src/tools/AgentTool/AgentTool.tsx:579) puede crear un worktree Git por agente, registra tareas background y conserva worktrees que contienen cambios. La sesion marca su estado terminal antes de limpiezas potencialmente bloqueantes.

Regla sugerida:

- ejecucion mutante en un worktree propio;
- si no existe Git o falla la creacion, lock exclusivo de mutacion por workspace;
- lecturas paralelas solo sobre un snapshot/logical version consistente;
- aplicar resultados al workspace principal con diff y resolucion de conflictos.

## Historial de archivos y sesiones

[`fileHistory.ts`](/Users/edi/Documents/GitHub/other-code/src/utils/fileHistory.ts:198) crea snapshots logicos y restaura solo archivos registrados, incluyendo existencia previa y permisos. FileEdit, FileWrite y Bash registran el estado antes de escribir.

Este journal selectivo es menos costoso que copiar el workspace completo. No obstante, Bash puede mutar rutas que el parser no anticipo; para cubrirlo se necesita Git/worktree, overlay o trazado de filesystem.

La persistencia separa transcript durable de progreso frecuente de UI. Los registros conservan padres logicos, cwd, branch Git y agente, y reconstruyen la cadena hoja-raiz con deteccion de ciclos.

CodeMyCode debe conservar SQLite y hacer explicitas las relaciones entre mensaje, turno, rama, activacion y checkpoint. No es recomendable adoptar el JSONL tal cual: el propio codigo reconoce que algunas sesiones pueden crecer hasta gigabytes.

## Resultados grandes, contexto y memoria

[`toolResultStorage.ts`](/Users/edi/Documents/GitHub/other-code/src/utils/toolResultStorage.ts:130) guarda resultados grandes una sola vez y devuelve al modelo un preview con referencia. Esto evita duplicar logs y diffs en transcript, base y prompts.

La memoria de sesion se actualiza al superar umbrales y en pausas naturales. El subagente de memoria solo puede editar su archivo asignado. La memoria durable excluye hechos derivables del codigo, recetas efimeras, estado Git y la tarea actual, y exige verificar vigencia.

Para CodeMyCode, cada memoria deberia tener:

- tipo y scope;
- fuente/procedencia;
- fecha de creacion y ultima validacion;
- confianza y caducidad;
- regla de exclusion de secretos y estado temporal;
- relacion con proyecto, no con un worktree accidental.

## MCP y plugins

MCP modela transportes stdio, HTTP, SSE, WebSocket y SDK, con estados `connected`, `failed`, `needs-auth`, `pending` y `disabled`. Convierte tools externas al contrato interno con namespacing y anotaciones de riesgo.

Es una ruta razonable para extender CodeMyCode sin incrustar todas las tools en Rust, pero debe llegar con scopes visibles, schema estricto, timeout corto, reconexion acotada y revocacion. El timeout observado de aproximadamente 27,8 horas no es apropiado.

Los plugins tienen manifests, errores discriminados, proteccion contra homografos de marketplaces, resolucion de dependencias y deteccion de ciclos. Son una referencia de fase posterior: plugins antes de sandbox/trust ampliarian demasiado la superficie de ataque.

## OAuth y secretos

[`auth.ts`](/Users/edi/Documents/GitHub/other-code/src/utils/auth.ts:1345) relee credenciales, toma un lock entre procesos, comprueba si otro proceso ya refresco, reintenta y persiste el token. Tambien deduplica refreshes simultaneos.

Ese patron debe adaptarse a CodeMyCode. No debe copiarse el fallback de secretos observado: Keychain se usa en macOS, pero otras plataformas pueden caer a un archivo `0600` en texto plano. La aplicacion necesita Keychain, Windows Credential Manager y Secret Service/libsecret; un fallback inseguro requiere consentimiento explicito.

## Matriz de utilidad

| Area | Patron aprovechable | Precaucion |
| --- | --- | --- |
| Motor | Engine por conversacion, stream y presupuestos. | No copiar monolitos generados. |
| Tools | Schemas, uniones discriminadas y abort. | Reescribir contratos en Rust. |
| Rutas | Ancestro existente + symlinks + containment. | Añadir API de capacidades y TOCTOU. |
| Shell | Analisis por capas. | No sustituye sandbox. |
| Concurrencia | Lecturas paralelas, mutaciones seriales. | Requiere version/locks/worktree. |
| Checkpoints | Journal de archivos tocados. | Shell exige Git/overlay adicional. |
| Sesiones | Padre logico, branch y recovery. | Conservar SQLite. |
| OAuth | Lock, relectura, deduplicacion y persistencia. | Keyring multiplataforma. |
| Extensiones | MCP namespaced; plugins con dependencias. | Solo despues de trust/sandbox. |

## Decision Adopt / Adapt / Avoid

### Adoptar como concepto

- Engine y cancelacion por conversacion.
- Contratos tipados de tools y estados terminales.
- Validacion antes de aprobacion/ejecucion.
- Lecturas paralelas y mutaciones seriales.
- Resolucion rigurosa de destinos inexistentes y symlinks.
- Worktree por ejecucion mutante o lock exclusivo.
- Resultados grandes fuera del transcript.
- OAuth refresh con lock y persistencia.
- Memoria con procedencia, frescura y exclusiones.

### Adaptar

- Journal selectivo junto con Git diff/worktree.
- MCP con seguridad y timeouts propios.
- Modelo de plugins solo en una fase posterior.
- Compactacion y sesiones sobre SQLite, no copiando su formato.

### Evitar

- Copiar codigo sin procedencia/licencia verificadas.
- Usar esta carpeta como dependencia o base de build.
- Sandbox apagado/fail-open.
- Fallback de secretos en texto plano por defecto.
- Monolitos reconstruidos de cientos de KiB.
- Timeouts externos de muchas horas.
- Asumir que los shims reproducen el comportamiento original.

## Recomendaciones priorizadas derivadas de esta carpeta

### P0

1. No integrar codigo de `other-code` sin aclarar su origen.
2. Cerrar autoridad de proyecto y canonicalizacion de rutas.
3. Worker sandboxed fail-closed y red controlada.
4. Worktree/lock para mutaciones concurrentes.
5. Tool calls y estados tipados.
6. Refresh OAuth durable y keyring multiplataforma.

### P1

1. Extraer runtime por chat del IPC Tauri.
2. Executor con lecturas paralelas, escrituras seriales y orden determinista.
3. Journal de mutaciones + Git diff/worktree.
4. Relaciones padre y recovery transaccional en SQLite.
5. Separar progreso efimero de eventos durables.

### P2/P3

1. Presupuestos y artefactos para resultados grandes.
2. Memoria con procedencia/TTL.
3. MCP seguro.
4. Plugins y background agents solo tras estabilizar aislamiento.
