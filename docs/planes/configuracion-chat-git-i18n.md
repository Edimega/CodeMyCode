# Configuración por chat, modelos, MCP, idiomas y Git

> Contrato aprobado para la siguiente evolución. Un elemento solo pasa a “operativo” después de migración, pruebas y UI conectada.

## Resultado esperado

Cada chat conserva su conexión, modelo y política Safety. El agente principal y cualquier hijo sin personalización heredan esa ruta; un hijo personalizado solo sustituye conexión y modelo. Los proveedores pueden descubrir modelos cuando exponen un endpoint público y el usuario siempre puede añadir IDs manuales.

## Resolución de modelo

```text
agente principal (ceo)       -> ruta del chat
hijo con override explícito  -> ruta del override
hijo sin override            -> ruta del chat
```

- El selector del chat es autoritativo para `ceo`.
- Cambiar la configuración mientras existe una ejecución afecta al siguiente turno; el turno activo conserva una instantánea inmutable.
- Una conexión o modelo que desaparezca del catálogo se marca como no disponible, pero no se sustituye en silencio.
- Los presupuestos de contexto siguen siendo límites internos del runtime. No forman parte del formulario de personalización de agentes.

## Catálogo de modelos

El host nativo consulta y normaliza los endpoints oficiales, nunca el WebView:

| Proveedor | Descubrimiento |
|---|---|
| OpenAI | `GET /v1/models` |
| OpenRouter | `GET /api/v1/models` |
| Anthropic | `GET /v1/models`, con `x-api-key` y versión Anthropic |
| Gemini | `GET /v1beta/models`, paginado |
| OpenAI-compatible local | `GET {base_url}/models` |
| Codex OAuth / Antigravity | manual o caché hasta disponer de un contrato público estable |

Cada conexión guarda `discovery_mode` y `manual_models`. El resultado combina remoto y manual, deduplica por ID, informa origen/fecha/error y no expone credenciales.

## Configuración y Safety del chat

`ChatRuntimeSettings` contiene `ModelRoute`, idioma conversacional y `ChatSafetyPolicy`, además de una revisión optimista. La política separa filesystem, shell y red en `ask/allow/deny` según corresponda. Las restricciones críticas del host —secretos, `.git`, políticas, rutas externas y destrucción— no se pueden desactivar ni siquiera en modo autónomo.

Las reglas recordadas, aprobaciones pendientes y trust temporal deben llevar `chat_id`; una autorización de un chat nunca se reutiliza en otro.

## MCP completo

Una definición admite:

- transporte `stdio`, `streamable_http` o `sse` heredado;
- `command`, vector `args`, `cwd` y entorno para `stdio`;
- `url` y headers para remoto;
- timeouts de arranque/petición y `auto_start`;
- valores secretos persistidos por referencia segura;
- estado observado, lifecycle, negociación de capacidades y descubrimiento de tools/resources/prompts en runtime.

`context7` y `chrome-devtools` permanecen incorporados e inmutables salvo `disabled`. Las configuraciones custom pueden crearse, editarse y eliminarse. Nunca se concatena un comando mediante shell.

## Idiomas

La interfaz soporta inicialmente `es` y `en` mediante claves tipadas. El idioma de UI se guarda en configuración de aplicación; no se traducen código, rutas, IDs, entradas del usuario ni salida cruda de proveedores. Los estados y acciones visibles sí se localizan.

## Git real

Las ramas de conversación de SQLite no sustituyen Git. Cada chat debe asociarse a una rama Git local real y cada fork crear una rama real desde el commit/turno seleccionado. Los cambios aceptados, incluida la documentación, se registran en commits auditables del chat. Rewind usa operaciones Git verificadas y requiere árbol limpio o una decisión explícita sobre cambios sin guardar; nunca descarta trabajo silenciosamente.

Las pruebas Git se ejecutan únicamente en repositorios temporales. La implementación no altera ramas, staging ni historial del repositorio de desarrollo actual.

## Gates de aceptación

- Dos chats conservan rutas y Safety diferentes después de reiniciar.
- CEO e hijo sin override usan el modelo del chat; un hijo personalizado usa exactamente su proveedor/modelo.
- Catálogos remoto+manual se normalizan, cachean, deduplican y fallan sin filtrar secretos.
- Los tres transportes MCP hacen roundtrip de configuración; builtins no se borran ni se mutan.
- Las claves `es`/`en` tienen paridad y los flujos principales no muestran mezcla de idioma.
- Fork/rewind operan sobre un repositorio temporal con ramas y commits Git reales.
- Suites Rust, frontend y pruebas adversariales completas pasan.

