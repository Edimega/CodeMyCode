# Investigacion tecnica de CodeMyCode

Esta carpeta conserva la fotografia tecnica usada para decidir la siguiente etapa del proyecto. Los documentos separan hechos observados, comparaciones externas e inferencias; no son una especificacion de producto ni autorizan por si mismos cambios funcionales.

La fotografía de “estado actual” describe el punto de partida. El estado posterior a los primeros cambios se mantiene en [`provider-agent-runtime-2026-07-20.md`](./provider-agent-runtime-2026-07-20.md), [`../planes/README.md`](../planes/README.md) y las fichas de [`../modulos/`](../modulos/).

## Corte de la investigacion

- Fecha: 2026-07-20.
- CodeMyCode: commit base `99e00bc`, evaluado junto con los cambios locales que ya existian al iniciar la investigacion.
- OpenCode: release estable `v1.18.3@127bdb30784d508cc556c71a0f32b508a3061517`; se contrasto con `dev@3033afba5134c486dc3f8f5ae96c8b653285eeda`.
- Grok Build: `xai-org/grok-build@a881e6703f46b01d8c7d4a5437683546df30449d`; su `SOURCE_REV` declara `c5c4ce03436b4bb2cec43d3feaa27dee0109bf37` como revision del monorepo de origen.
- `other-code`: copia local sin repositorio Git, README ni licencia verificable; el analisis se limita a lectura tecnica y de procedencia.

## Documentos

1. [Estado actual de CodeMyCode](./codemycode-current-state.md)
2. [Inventario y limpieza realizada](./cleanup-2026-07-20.md)
3. [Analisis de `other-code`](./other-code.md)
4. [Analisis de OpenCode](./opencode.md)
5. [Analisis de Grok Build](./grok-build.md)
6. [Comparativa y hoja de ruta recomendada](./comparison-and-roadmap.md)
7. [Síntesis de proveedores, contexto y runtime multiagente](./provider-agent-runtime-2026-07-20.md)

## Criterio de uso

- **Adoptar**: patron compatible con el producto y con un costo razonable.
- **Adaptar**: idea valiosa, pero no conviene copiar su implementacion o arquitectura completa.
- **Evitar**: patron que amplifica los riesgos actuales o cuya procedencia/licencia no permite reutilizacion segura.

Las fuentes externas se enlazan a paginas oficiales o a archivos fijados por commit para que el analisis siga siendo reproducible aunque cambien las ramas principales.
