import { createServer } from 'node:http';
import { mkdirSync } from 'node:fs';
import { join } from 'node:path';
import { defaults, handle, newAnalytics } from './app.ts';

const port = Number(process.env.PORT ?? 8080);
const dataDir = process.env.DATA_DIR ?? '/data';
mkdirSync(dataDir, { recursive: true });
const analytics = newAnalytics(join(dataDir, 'analytics.db'));
const deps = { ...defaults, analytics, analyticsToken: process.env.ANALYTICS_TOKEN };
const handler = analytics.wrap((req, res) => handle(req, res, deps));

const server = createServer((req, res) => {
  handler(req, res).catch((err: unknown) => {
    console.error(err);
    if (!res.headersSent) res.writeHead(500, { 'content-type': 'application/json' });
    res.end('{"error":"internal"}');
  });
});

server.listen(port, () => console.log(`listening on :${port}`));
for (const sig of ['SIGTERM', 'SIGINT'] as const) {
  process.on(sig, () =>
    server.close(() => {
      analytics.close();
      process.exit(0);
    }),
  );
}
