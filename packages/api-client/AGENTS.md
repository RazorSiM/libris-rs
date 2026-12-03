# `packages/api-client` — OpenAPI TypeScript Client

- Generated from `services/api/openapi.json` into gitignored `src/generated/` via `@hey-api/openapi-ts`.
- Keep `src/generated/` untouched by hand; update `utoipa` annotations and response schemas in `services/api/`, then regenerate:
  `pnpm openapi:export && pnpm codegen:client && pnpm --filter @libris/api-client typecheck`
- Place any manual client helpers or re-exports in `src/index.ts`.
