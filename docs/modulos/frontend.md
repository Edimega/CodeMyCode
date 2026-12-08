# Módulo: frontend desktop

## Responsabilidad

React presenta chats, timeline, configuración, knowledge, aprobaciones y red de agentes; Tauri `invoke`/eventos es su única frontera con el host. Hoy `App.tsx` concentra casi todo el estado.

## Archivos y contratos

- `src/App.tsx`: tipos runtime, estado canónico de la ventana, IPC y caché efímera por chat.
- `Sidebar.tsx`: tabs Connections/Agents/MCP/Safety; edita conexiones simultáneas, credenciales redactadas, 24 overrides, fallbacks, budgets y política.
- `ChatWindow.tsx`: entrada/timeline; debe aceptar mensajes de steering durante runs.
- `AgentTracker.tsx`: muestra ruta actual/último intento, budgets/uso y veredictos superiores en vivo; aún debe migrar de `agent_id` a instancias/run IDs durables.
- `index.css`: tokens y layout; evitar nuevos bloques inline cuando se modularicen vistas.

La UI reconcilia siempre `context7` y `chrome-devtools`: muestra comando/args de solo lectura y permite habilitar/deshabilitar. Safety declara honestamente que el modo guardado todavía no es un sandbox del SO. OAuth preserva borradores no guardados y no cambia rutas. Caveman no tiene toggle.

## Invariantes

- La UI muestra estado observado, nunca inventa que un agente/modelo está activo.
- Ya expone superior, ruta/modelo, presupuesto/uso, tools y revisión en vivo; tarea por instancia, archivos/diff y controles individuales siguen pendientes.
- **Objetivo:** voz resumirá la misma línea de eventos y enviará órdenes al mismo inbox; todavía no existe `VoiceFacade`.
- Secretos se muestran como estado/placeholder y se resuelven exclusivamente en el host.

## Verificación

`npm run build`; para flujos desktop sensibles, `npm run e2e:tauri`. La ruta/modelo y los veredictos actuales son session-scoped hasta implementar el journal del supervisor.
