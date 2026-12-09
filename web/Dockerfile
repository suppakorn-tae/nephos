# Multi-stage image for the nephos-web dashboard (NFR-05): Next.js standalone build, then a slim runtime.
FROM node:22-bookworm-slim AS build
RUN corepack enable
WORKDIR /src
COPY web/package.json web/pnpm-lock.yaml ./
RUN pnpm install --frozen-lockfile
# `web/` lands in /src; `openapi/` goes to /openapi so the generated-client
# scripts' `../openapi/nephos.json` path resolves like in the repo.
COPY web/ ./
COPY openapi/ /openapi/
ENV NEXT_TELEMETRY_DISABLED=1
RUN pnpm build

FROM node:22-bookworm-slim
WORKDIR /app
COPY --from=build /src/.next/standalone/ ./
COPY --from=build /src/.next/static /app/.next/static
COPY --from=build /src/public /app/public
USER node
ENV NODE_ENV=production PORT=3000 HOSTNAME=0.0.0.0 NEPHOS_API_URL=http://nephos:8080
EXPOSE 3000
CMD ["node", "server.js"]
