# AGENTS.md — Contrato de trabajo de CodeMyCode

CodeMyCode es una aplicación desktop Tauri 2: React/TypeScript presenta chats, agentes y controles; Rust ejecuta el runtime multiagente, proveedores LLM, herramientas, persistencia SQLite y checkpoints. `agents/` define el organigrama y `docs/` es el mapa canónico para localizar cambios sin cargar el repositorio completo.

## Mapa de contexto

- Leer `docs/INDICE.md` antes de explorar código y respetar toda marca `⛔ no leer entero`.
- Para correcciones, consultar primero `docs/sintomas.md`.
- Consultar `docs/decisiones.md` antes de cambiar una decisión vigente.
- Abrir solo las fichas necesarias de `docs/modulos/`; usar los rangos indicados para archivos grandes.
- Buscar símbolos con `rg` y abrir únicamente el fragmento requerido. No cargar completos `engine.rs`, `db.rs`, `lib.rs`, `App.tsx`, locks, artefactos ni checkpoints.

## Filosofía de código

Escalera del senior perezoso: ¿hace falta? → ¿ya existe? → stdlib/plataforma → una dependencia ya instalada → el mínimo que funciona tras entender el problema. Borrar > añadir; gana el diff más corto que resiste producción. Calidad de producción: errores manejados, entradas validadas, secretos fuera de texto plano y datos del usuario preservados.

## Restricciones DURAS

1. Conservar Tauri 2 + React/TypeScript + Rust + SQLite; no sustituir el stack ni el organigrama de `agents/` sin una decisión documentada.
2. El agente principal conserva objetivo, planificación, revisión, corrección e integración. Ninguna respuesta de un hijo se considera aceptada hasta pasar por su superior.
3. Un subagente recibe solo el contrato de su tarea, resúmenes y fragmentos necesarios; nunca el historial completo por defecto. Todo límite de tokens, tiempo, pasos, herramientas y archivos debe aplicarse en runtime, no solo en prompts.
4. La comunicación interna compacta (modo Caveman) permanece activa; no debe existir control para desactivarla. La respuesta final al usuario debe conservar lenguaje natural y claro.
5. Proveedor y modelo se resuelven por instancia de agente mediante identificadores estables. Credenciales, transporte, catálogo de modelos y política de fallback son capas separadas.
6. Integraciones Anthropic de producción usan mecanismos públicos documentados (API key o identidad de carga). No copiar endpoints privados, client IDs ni tokens OAuth de Claude Code u otros clientes.
7. `context7` y `chrome-devtools` son MCP incorporados: pueden deshabilitarse, pero no eliminarse ni alterar silenciosamente su definición base.
8. Ningún modo autónomo elimina las fronteras críticas: secretos, rutas externas, acciones destructivas y cambios de política requieren control explícito. Una aprobación de prompt no sustituye sandbox ni validación de rutas.
9. Canonicalizar y volver a validar rutas justo antes de leer/escribir; separar permisos de filesystem, shell y red; los comandos deben poder cancelarse junto con su grupo de procesos.
10. Preservar cambios preexistentes y no relacionados. No restaurar `.codemycode/`, imágenes borradas ni modificar trabajo del usuario por limpieza mecánica.
11. `target/`, `dist/`, `node_modules/`, `.codemycode/`, locks y binarios son artefactos o datos: no documentarlos leyendo su contenido completo ni versionar nuevos derivados.
12. Mantener compatibilidad de configuración mediante migraciones explícitas y probadas; nunca perder credenciales, chats ni estados por una deserialización incompatible.

## Verificación esperada (criterio de "hecho")

- Frontend: `npm run build`; debe terminar con TypeScript y Vite en código 0.
- Backend: `cd src-tauri && cargo test`; todas las pruebas deben aprobar y el conteo no disminuir sin justificación.
- Formato Rust: `cd src-tauri && cargo fmt -- --check` para cambios Rust.
- Integración desktop sensible: `npm run e2e:tauri`; el proceso debe iniciar y sobrevivir el smoke test.
- Release completo, solo cuando el alcance lo justifique: `npm run release:check`.
- Añadir pruebas de valores y estados: resolución proveedor/modelo, presupuestos, migración, MCP obligatorios, permisos, cancelación y review gate; no basta comprobar que una función “corrió”.

## Delegación y propiedad

- Delegar construcción sustancial solo con contratos independientes y acotados; el principal diseña y audita.
- El agente principal debe poder detener, reorientar o reasignar hijos y modelos cuando llegue una instrucción nueva.
- No ejecutar dos escritores sobre los mismos archivos; usar áreas disjuntas, leases o worktrees.
- Cada ejecución debe exponer padre, tarea, modelo, presupuesto, estado, herramientas, archivos, evidencia y causa de cancelación.
- No hacer `git commit`, `push`, releases ni acciones externas salvo solicitud explícita.
- Al delegar construcción, usar el worker configurado por el entorno; el principal revisa el diff y verifica de forma independiente.

## Deuda intencional

Los atajos se marcan `// ponytail: <techo>, <disparador>` y se registran en `docs/decisiones.md` cuando afecten arquitectura o seguridad.

## Documentación

Tras cualquier cambio: actualizar `docs/INDICE.md`, la ficha del módulo tocado y `docs/decisiones.md` si se tomó una decisión. Un cambio con docs desfasadas no está hecho.
