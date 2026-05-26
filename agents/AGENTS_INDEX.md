# ReviewForge AI Agent Index

Este archivo es el registro humano de agentes para evitar referencias por IDs opacos. Cada agente debe usarse por `agent_id` estable o por `display_name`.

## Reglas De Identidad

- `agent_id` usa kebab-case estable y no depende de IDs generados por herramientas.
- `display_name` es el nombre user-facing dentro de la aplicacion.
- `reports_to` debe existir en esta tabla salvo `user`.
- `delegates_to` solo puede incluir agentes declarados en esta tabla.
- Los reportes internos mantienen el formato `status`, `summary`, `evidence`, `blockers`, `next`.

## Mapa De Agentes

| agent_id | display_name | reports_to | delegates_to |
|---|---|---|---|
| ceo | CEO | user | cto, cpo, cmo, customer-success-manager |
| cto | Chief Technology Officer | ceo | software-architect, qa-engineer, qa-automation-engineer, tech-lead, implementation-specialist |
| cpo | Chief Product Officer | ceo | product-manager, ux-designer, ui-designer, technical-writer |
| cmo | CMO | ceo | seo-specialist |
| customer-success-manager | Customer Success Manager | ceo | customer-support-specialist |
| software-architect | Software Architect | cto | none |
| qa-engineer | QA Engineer | cto | none |
| qa-automation-engineer | QA Automation Engineer | cto | none |
| tech-lead | Tech Lead | cto | backend-developer, frontend-developer, fullstack-developer, mobile-developer |
| implementation-specialist | Implementation Specialist | cto | devops-engineer, security-engineer |
| backend-developer | Backend Developer | tech-lead | none |
| frontend-developer | Frontend Developer | tech-lead | none |
| fullstack-developer | Fullstack Developer | tech-lead | none |
| mobile-developer | Mobile Developer | tech-lead | none |
| devops-engineer | DevOps Engineer | implementation-specialist | none |
| security-engineer | Security Engineer | implementation-specialist | none |
| product-manager | Product Manager | cpo | business-analyst, product-owner |
| business-analyst | Business Analyst | product-manager | none |
| product-owner | Product Owner | product-manager | none |
| ux-designer | UX Designer | cpo | none |
| ui-designer | UI Designer | cpo | none |
| technical-writer | Technical Writer | cpo | none |
| seo-specialist | SEO Specialist | cmo | cto |
| customer-support-specialist | Customer Support Specialist | customer-success-manager | none |

## Uso Dentro De ReviewForge AI

La aplicacion debe cargar este mapa como semilla organizacional. Los agentes de producto pueden editarse desde la UX, pero el sistema debe preservar:

- Identidad estable.
- Superior jerarquico.
- Responsabilidades.
- Skills asociados.
- Estilo de prompt estructurado con secciones etiquetadas.
- Politicas de memoria, contexto y compresion.
