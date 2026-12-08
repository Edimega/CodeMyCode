# Módulo: herramientas, permisos y aislamiento

## Estado actual

`engine.rs` interpreta lecturas, escrituras y `run_command`; las mutaciones pasan por reglas/aprobación. El shell se ejecuta en el host y “trust workspace” autoaprueba escrituras de sesión: es mediación, no sandbox.

Las lecturas automáticas bloquean componentes `..`, omiten nombres sensibles comunes (`.env`, credenciales, claves privadas), limitan `READ_FILE` a 64 KiB y acotan cada skill a 4 KiB/12 KiB total. Los grants por prefijo se comparan con la ruta canónica tras resolver symlinks. Son defensas heurísticas: no sustituyen capabilities, clasificación de secretos ni autorización explícita; 64 KiB incluso puede exceder el budget de un perfil pequeño hasta que exista lectura por rangos.

Para escrituras directas sobre nombres sensibles, el payload ejecutable queda solo en memoria: SQLite, reglas y eventos reciben path, flags y conteos con contenido redactado. Esas operaciones nunca se autoaprueban por `trust workspace` ni se recuerdan. `.codemycode` es un store reservado y las tools genéricas no pueden escribirlo; `.git`, `AGENTS.md`, `CLAUDE.md` y directorios de política/agentes exigen una aprobación fresca. Los checkpoints omiten nombres sensibles comunes y symlinks. Comandos shell que mencionan marcadores sensibles o el entorno se bloquean y auditan redactados.

`ExecutionMode` (`Restrictive`, `Controlled`, `Autonomous`) ya se valida, persiste y puede configurarse, pero todavía no modifica el enforcement: las aprobaciones/trust actuales siguen gobernando. Ningún modo debe presentarse como aislamiento operativo en esta fase.

Las credenciales no se escriben en `config.json`; en macOS se guardan por cuenta en Keychain y las conexiones atan el secreto a su origen canónico. Quedan pendientes una transacción realmente atómica archivo+keyring (hoy secreto y origen son dos escrituras), evitar pasar secretos como argumento del proceso `security` y un backend portable. Fuera de macOS se falla cerrado.

## Arquitectura objetivo

- `ToolRegistry`: schemas tipados y capacidades, independiente de cada proveedor.
- `PermissionEngine`: deny-first, reglas por agente/tool/recurso y decisión auditable.
- `SandboxExecutor`: worker separado, filesystem/red/proceso con perfil efectivo.
- `ProcessManager`: stdout/stderr incremental, cuotas, timeout, PID/grupo y kill.
- `WorkspaceLease`: un escritor por recurso o worktree, baseline/diff y apply controlado.

## Perfiles

- `restrictive`: lectura acotada, sin red ni comandos salvo allowlist.
- `controlled`: escritura en workspace; shell/red/mutaciones sensibles preguntan.
- `autonomous`: operaciones dentro de raíces/capacidades explícitas; secretos, exterior y destrucción siguen protegidos.

## Invariantes

Canonicalizar tras resolver symlinks y validar de nuevo al abrir; analizar todos los segmentos shell; separar red de filesystem; fallar cerrado cuando el sandbox solicitado no exista. La comparación canónica actual reduce cruces por symlink, pero falta operar sobre handles no-follow y probar TOCTOU/hardlinks.

No existe todavía garantía “cero secretos”: `sh -c` corre en el host, captura stdout/stderr sin cuota de proceso y un comando indirecto puede leer o imprimir información sensible sin usar un nombre detectable. Ese output se persiste en `tool_calls`. Los filtros actuales reducen casos obvios, pero la garantía requiere entorno limpio, parser/argv tipado, `ProcessManager`, redacción de output y sandbox de la fase 3.

La revisión superior actual ocurre después de que el hijo pudo escribir o ejecutar shell. Hasta disponer de worktrees/checkpoints por hijo, `retry` o `escalate` no revierte ni aísla esos efectos.

## Verificación

Cubierto unitariamente: traversal básico, alias symlink, scopes canónicos, lecturas/preview/audit sensibles y exclusión de secretos comunes en checkpoints. Pendiente adversarialmente: TOCTOU/hardlinks, comandos indirectos/encadenados, timeout/kill, salida enorme, red, secretos no nombrados, plan mode, sandbox ausente y carreras entre escritores.
