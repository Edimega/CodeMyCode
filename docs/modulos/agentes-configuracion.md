# Módulo: definiciones del equipo

## Contrato

`agents/AGENTS_INDEX.md` define 24 roles y el grafo superior/delegados. Para cada rol, `AGENT.md` aporta misión/ownership/flujo/gates y `instructions/` aporta `HEARTBEAT.md`, `SOUL.md` y `TOOLS.md`.

## Inventario individual

| Rol/carpeta | `AGENT.md` | `HEARTBEAT.md` | `SOUL.md` | `TOOLS.md` |
|---|---:|---:|---:|---:|
| CEO | 49 | 42 | 33 | 47 |
| Chief Technology Officer | 49 | 43 | 22 | 48 |
| Chief Product Officer | 48 | 42 | 12 | 47 |
| CMO | 47 | 40 | 32 | 44 |
| Tech Lead | 48 | 42 | 13 | 47 |
| Implementation Specialist | 46 | 40 | 12 | 45 |
| Product Manager | 46 | 40 | 20 | 45 |
| SEO Specialist | 45 | 39 | 18 | 29 |
| Backend Developer | 46 | 39 | 30 | 44 |
| Business Analyst | 46 | 39 | 30 | 44 |
| Customer Success Manager | 45 | 39 | 30 | 44 |
| Product Owner | 45 | 39 | 20 | 44 |
| Software Architect | 45 | 39 | 14 | 44 |
| Frontend Developer | 45–46 | 39 | 12 | 44 |
| Fullstack Developer | 45–46 | 39 | 12 | 44 |
| Mobile Developer | 45–46 | 39 | 12 | 44 |
| QA Engineer | 45–46 | 39 | 12 | 44 |
| QA Automation Engineer | 45–46 | 39 | 12 | 44 |
| DevOps Engineer | 45–46 | 39 | 12 | 44 |
| Security Engineer | 45–46 | 39 | 12 | 44 |
| UX Designer | 45–46 | 39 | 12 | 44 |
| UI Designer | 45–46 | 39 | 12 | 44 |
| Technical Writer | 45–46 | 39 | 12 | 44 |
| Customer Support Specialist | 45–46 | 39 | 12 | 44 |

Cada fila representa los cuatro archivos de esa carpeta; consultar solo el rol asignado. `memory/*.md` y `plans/*.md` son históricos y no los carga el parser actual.

## Deriva conocida

El título de `AGENTS_INDEX.md` conserva “ReviewForge AI”. Las secciones `Memory`/`Report Format` no controlan directamente el runtime. Modelo, primary/fallbacks y budgets ya residen en configuración tipada por rol; capabilities y permisos por instancia siguen pendientes y no deben duplicarse en 24 prompts.
