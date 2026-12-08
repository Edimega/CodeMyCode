# Módulo: persistencia y checkpoints

## Responsabilidad actual

`db.rs` mantiene SQLite por workspace para chats, ramas, turnos, activaciones, tools, permisos y memoria FTS5. `snapshot.rs` copia archivos antes/después y conserva manifiestos SHA-256; omite symlinks y nombres sensibles comunes, pero no es todavía un almacén cifrado ni un clasificador universal de secretos.

La configuración runtime vive en `config.json` sin secretos; Keychain macOS conserva campos legacy, tokens Codex y credenciales por conexión/origen. La migración desde `LlmConfig` legacy es idempotente, mantiene campos espejo y reconcilia MCP incorporados.

## Contratos objetivo

- SQLite sigue siendo modelo consultable.
- Un journal append-only registra ciclo de vida de runs, tools, permisos, modelos, presupuestos, steering, revisiones y cancelación.
- Al arrancar, todo `running` sin worker vivo pasa transaccionalmente a `interrupted`.
- Provider settings guardan referencias; secretos viven en almacenamiento seguro del SO.
- Migraciones son versionadas, idempotentes y reversibles mediante backup/rollback explícito.

## Riesgos

Los snapshots completos son costosos/no atómicos; `.codemycode` no debe versionarse. El host ya canonicaliza el proyecto seleccionado y rechaza IPC de archivos/skills/ejecución/trust que apunte a otro workspace. Aún falta un `WorkspaceId` durable y handles capability-based. Ruta/modelo/budget/revisiones del tracker son efímeros: `activations` no tiene `run_id`, journal ni snapshot operativo completo. Guardar secreto+origen en Keychain y luego `config.json` tampoco es todavía una única transacción recuperable: un fallo intermedio exige slots versionados y commit/rollback en una fase posterior.

## Verificación

Pruebas de migración desde bases/config previas, crash/recovery, concurrencia, retención y manifests; `cargo test`.
