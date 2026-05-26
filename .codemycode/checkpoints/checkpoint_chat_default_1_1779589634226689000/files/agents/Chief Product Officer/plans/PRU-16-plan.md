# Plan: ReviewForge AI MVP

## 1. Product Vision

**Vision**: Revisión de código asistida por IA para equipos que necesitan detectar riesgos reales antes de hacer merge.

**Mission**: Reducir tiempo de revisión y falsos negativos usando análisis determinístico, contexto controlado de diffs y hallazgos estructurados validados.

**Target Customers**: Desarrolladores, tech leads y equipos con alto volumen de pull requests.

## 2. Product Roadmap

### Phase 1: MVP Operativo
- CLI `reviewforge review` para diffs locales reales.
- Webhook de GitHub Pull Requests con validación de firma.
- Motor de análisis híbrido: reglas determinísticas y proveedor LLM configurable.
- Persistencia de ejecuciones, hallazgos, modelos y versiones de prompt.
- Dashboard con métricas reales, estado vacío y revisión de resultados.

### Phase 2: Calidad y Adopción
- Evaluación versionada con fixtures de diffs conocidos.
- Marcado de falsos positivos y resultados resueltos.
- Mejoras de precisión por lenguaje y reglas de repositorio.

### Phase 3: Escala
- Self-hosted hardening, límites por repositorio y colas distribuidas.
- Métricas de costo/latencia por proveedor y modelo.
- Políticas organizacionales y auditoría avanzada.

## 3. PM Team Structure

| Role | Count | Reports To |
|------|-------|------------|
| Product Manager | 1 | CPO |
| Product Owner | 2 | PM |
| Business Analyst | 1 | PM |

## 4. Next Steps
- [ ] Validar instalación local con Docker Compose.
- [ ] Ejecutar pruebas de CLI, parser de configuración, parser de diff y webhook.
- [ ] Documentar setup de OpenAI/OpenRouter sin guardar secretos en YAML.
