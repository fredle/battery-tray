# Battery Tray server

The backend for Battery Tray: Node 24 running TypeScript directly (type
stripping, so no enums, namespaces or parameter properties) with no build step.

- `npm install`, then `npm test` and `npx tsc` (type check only).
- `npm start` listens on `PORT` (default 8080). `GET /healthz` answers `{"ok":true}`.
- Settings come from environment variables. On the host they live in
  `/srv/apps/battery-tray/deploy/.env` (see `deploy/app.env.example`).
- Persistent data goes under `DATA_DIR` (`/data` in the container, a named volume).
- Secret files (keys) go in `/srv/apps/battery-tray/deploy/secrets/` on the host and
  appear read-only under `/run/secrets/` in the container.

## Deploy

From app-factory: `./factory.ps1 deploy battery-tray`. It packs this folder (never
`.env`, secrets, `node_modules` or databases), copies it to the shared backend
host over IAP and runs `deploy/install.sh` there. That rebuilds the container
and routes `APP_DOMAIN` to it with automatic HTTPS.

The first deploy stops after creating `deploy/.env` on the host. Fill it in
(`./factory.ps1 host` prints the SSH command), point the domain's DNS A record
at the host's IP, and deploy again.

## Analytics

Usage numbers for the admin dashboard (Backends tab). `src/analytics.ts` is the shared module,
copied verbatim from app-factory's template; do not edit it here. It keeps its own SQLite file,
`analytics.db`, in `DATA_DIR` (apart from anything else) and never throws into a request.

- `METRICS` in `src/app.ts` lists what Battery Tray reports: buy clicks (crawlers excluded),
  buy while not on sale, purchases (distinct paid sessions, stored only as salted hashes),
  licence key page views, thanks page without a valid session, unpaid/unknown sessions and Stripe
  lookup failures. HTTP requests, 4xx, 5xx and p50/p95 latency come from `analytics.wrap()` in `main.ts`.
- `GET /internal/analytics` needs `Authorization: Bearer <ANALYTICS_TOKEN>` (404 when unset,
  401 when wrong). `deploy/install.sh` creates the host-wide token in `/srv/apps/.analytics-token`
  and writes it into `deploy/.env`. The dashboard reads it at `http://battery-tray:8080/internal/analytics`
  over the docker network (the compose network alias is `battery-tray`).
- Never put emails or raw ids in a metric; `active()` hashes the id it is given.
