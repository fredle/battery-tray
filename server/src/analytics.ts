// Usage analytics for a backend: daily counters, distinct-id "active" metrics, gauges and
// HTTP health (requests, 4xx, 5xx, latency percentiles). Own SQLite file, no dependencies.
// Copied verbatim into every server (template-server/server/src/analytics.ts is the source).
// The admin dashboard reads `report()` through GET /internal/analytics (see `serve`).
import { createHash, randomBytes, timingSafeEqual } from 'node:crypto';
import type { IncomingMessage, ServerResponse } from 'node:http';
import { DatabaseSync } from 'node:sqlite';

export type MetricKind = 'counter' | 'active' | 'gauge';
export interface MetricDef {
  key: string;
  label: string;
  kind: MetricKind;
  description?: string;
}
export interface AnalyticsOptions {
  app: string;
  metrics: MetricDef[];
  /** Epoch milliseconds; tests inject a fake clock. */
  now?: () => number;
  /** Days of history kept (default 400). */
  keepDays?: number;
  log?: (msg: string, extra?: Record<string, unknown>) => void;
}
export interface Totals {
  today: number;
  last7: number;
  prev7: number;
  last30: number;
  all: number;
}
export interface HttpDay {
  date: string;
  requests: number;
  e4xx: number;
  e5xx: number;
  p50: number;
  p95: number;
}
export interface AnalyticsReport {
  app: string;
  generatedAt: string;
  metrics: MetricDef[];
  days: { date: string; values: Record<string, number> }[];
  totals: Record<string, Totals>;
  gauges: Record<string, number>;
  http: { days: HttpDay[] };
}

export const ANALYTICS_PATH = '/internal/analytics';
const REPORT_DAYS = 90;
const DAY_MS = 86_400_000;
/** Upper bounds (ms) of the latency histogram buckets; the last one catches everything slower. */
const BUCKETS = [1, 2, 5, 10, 20, 50, 100, 200, 500, 1000, 2000, 5000, 10000];

const SCHEMA = `
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS counters (day TEXT NOT NULL, key TEXT NOT NULL, n INTEGER NOT NULL, PRIMARY KEY (day, key)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS actives (day TEXT NOT NULL, key TEXT NOT NULL, id TEXT NOT NULL, PRIMARY KEY (day, key, id)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS http_days (day TEXT PRIMARY KEY, requests INTEGER NOT NULL DEFAULT 0, e4xx INTEGER NOT NULL DEFAULT 0, e5xx INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS http_latency (day TEXT NOT NULL, bucket INTEGER NOT NULL, n INTEGER NOT NULL, PRIMARY KEY (day, bucket)) WITHOUT ROWID;
`;

const isoDay = (ms: number): string => new Date(ms).toISOString().slice(0, 10);

export class Analytics {
  readonly app: string;
  readonly metrics: MetricDef[];
  private readonly db: DatabaseSync;
  private readonly now: () => number;
  private readonly keepDays: number;
  private readonly log: (msg: string, extra?: Record<string, unknown>) => void;
  private readonly salt: string;
  private readonly gauges = new Map<string, () => number>();
  private prunedOn = '';

  constructor(path: string, opts: AnalyticsOptions) {
    this.app = opts.app;
    this.metrics = opts.metrics;
    this.now = opts.now ?? Date.now;
    this.keepDays = opts.keepDays ?? 400;
    this.log = opts.log ?? ((msg, extra) => console.error(JSON.stringify({ msg, ...extra })));
    this.db = new DatabaseSync(path);
    this.db.exec(SCHEMA);
    const row = this.db.prepare("SELECT value FROM meta WHERE key = 'salt'").get() as { value: string } | undefined;
    if (row) this.salt = row.value;
    else {
      this.salt = randomBytes(24).toString('base64url');
      this.db.prepare("INSERT INTO meta (key, value) VALUES ('salt', ?)").run(this.salt);
    }
    this.safe(() => this.prune());
  }

  private safe(fn: () => void): void {
    try {
      fn();
    } catch (error) {
      this.log('analytics failed', { error: String(error) });
    }
  }

  private today(): string {
    return isoDay(this.now());
  }

  /** Once per UTC day: drop rows older than `keepDays`. */
  private prune(): void {
    const day = this.today();
    if (this.prunedOn === day) return;
    this.prunedOn = day;
    const cutoff = isoDay(this.now() - this.keepDays * DAY_MS);
    for (const table of ['counters', 'actives', 'http_days', 'http_latency']) {
      this.db.prepare(`DELETE FROM ${table} WHERE day < ?`).run(cutoff);
    }
  }

  /** Adds `n` to today's counter. */
  count(key: string, n = 1): void {
    this.safe(() => {
      this.prune();
      this.db
        .prepare('INSERT INTO counters (day, key, n) VALUES (?, ?, ?) ON CONFLICT (day, key) DO UPDATE SET n = n + excluded.n')
        .run(this.today(), key, Math.round(n));
    });
  }

  /** Records that `id` was active today. Only a salted hash is stored. */
  active(key: string, id: string): void {
    this.safe(() => {
      this.prune();
      const hash = createHash('sha256').update(`${this.salt}\0${id}`).digest('hex').slice(0, 32);
      this.db.prepare('INSERT OR IGNORE INTO actives (day, key, id) VALUES (?, ?, ?)').run(this.today(), key, hash);
    });
  }

  /** Registers a value that is read at report time (e.g. rows in a table). */
  gauge(key: string, read: () => number): void {
    this.gauges.set(key, read);
  }

  /** One finished HTTP request. */
  request(_method: string, _path: string, status: number, ms: number): void {
    this.safe(() => {
      this.prune();
      const day = this.today();
      this.db
        .prepare(
          `INSERT INTO http_days (day, requests, e4xx, e5xx) VALUES (?, 1, ?, ?)
           ON CONFLICT (day) DO UPDATE SET requests = requests + 1, e4xx = e4xx + excluded.e4xx, e5xx = e5xx + excluded.e5xx`,
        )
        .run(day, status >= 400 && status < 500 ? 1 : 0, status >= 500 ? 1 : 0);
      let bucket = BUCKETS.findIndex((b) => ms <= b);
      if (bucket < 0) bucket = BUCKETS.length;
      this.db
        .prepare('INSERT INTO http_latency (day, bucket, n) VALUES (?, ?, 1) ON CONFLICT (day, bucket) DO UPDATE SET n = n + 1')
        .run(day, bucket);
    });
  }

  /** Wraps a request handler so every request is counted. The analytics route itself is not. */
  wrap<A extends IncomingMessage, B extends ServerResponse>(handler: (req: A, res: B) => unknown): (req: A, res: B) => Promise<void> {
    return async (req, res) => {
      const path = (req.url ?? '/').split('?')[0]!;
      if (path !== ANALYTICS_PATH) {
        const start = performance.now();
        res.once('finish', () => this.request(req.method ?? 'GET', path, res.statusCode, performance.now() - start));
      }
      await handler(req, res);
    };
  }

  /**
   * GET /internal/analytics with `Authorization: Bearer <token>`. Returns false when the request
   * is for some other path (so the caller carries on); otherwise answers it: 404 when no token
   * is configured, 401 when it is wrong, 200 with the report.
   */
  serve(req: IncomingMessage, res: ServerResponse, token: string | undefined): boolean {
    if ((req.url ?? '/').split('?')[0] !== ANALYTICS_PATH) return false;
    const reply = (status: number, body: unknown): boolean => {
      res.writeHead(status, { 'content-type': 'application/json', 'cache-control': 'no-store' });
      res.end(JSON.stringify(body));
      return true;
    };
    if (!token) return reply(404, { error: 'not_found' });
    const given = /^Bearer (.+)$/.exec(req.headers.authorization ?? '')?.[1] ?? '';
    const a = createHash('sha256').update(given).digest();
    const b = createHash('sha256').update(token).digest();
    if (req.method !== 'GET' || !timingSafeEqual(a, b)) return reply(401, { error: 'unauthorized' });
    try {
      return reply(200, this.report());
    } catch (error) {
      this.log('analytics report failed', { error: String(error) });
      return reply(500, { error: 'internal' });
    }
  }

  report(): AnalyticsReport {
    const nowMs = this.now();
    const dates: string[] = [];
    for (let i = REPORT_DAYS - 1; i >= 0; i--) dates.push(isoDay(nowMs - i * DAY_MS));
    const from = dates[0]!;
    const today = dates[REPORT_DAYS - 1]!;
    const d7 = dates[REPORT_DAYS - 7]!;
    const p7from = isoDay(nowMs - 13 * DAY_MS);
    const p7to = isoDay(nowMs - 7 * DAY_MS);
    const d30 = dates[REPORT_DAYS - 30]!;

    const defs = this.metrics.filter((m) => m.kind !== 'gauge');
    const perDay = new Map<string, Record<string, number>>(dates.map((d) => [d, Object.fromEntries(defs.map((m) => [m.key, 0]))]));
    const totals: Record<string, Totals> = {};
    for (const m of defs) totals[m.key] = { today: 0, last7: 0, prev7: 0, last30: 0, all: 0 };

    for (const r of this.db.prepare('SELECT day, key, n FROM counters').all() as { day: string; key: string; n: number }[]) {
      const t = totals[r.key];
      if (!t || !defs.some((m) => m.key === r.key && m.kind === 'counter')) continue;
      if (r.day >= from) {
        const v = perDay.get(r.day);
        if (v) v[r.key] = r.n;
      }
      if (r.day === today) t.today += r.n;
      if (r.day >= d7 && r.day <= today) t.last7 += r.n;
      if (r.day >= p7from && r.day <= p7to) t.prev7 += r.n;
      if (r.day >= d30 && r.day <= today) t.last30 += r.n;
      t.all += r.n;
    }

    const distinct = (key: string, lo: string, hi: string): number =>
      Number((this.db.prepare('SELECT COUNT(DISTINCT id) AS n FROM actives WHERE key = ? AND day >= ? AND day <= ?').get(key, lo, hi) as { n: number }).n);
    for (const m of defs.filter((x) => x.kind === 'active')) {
      const t = totals[m.key]!;
      for (const r of this.db.prepare('SELECT day, COUNT(*) AS n FROM actives WHERE key = ? AND day >= ? GROUP BY day').all(m.key, from) as { day: string; n: number }[]) {
        const v = perDay.get(r.day);
        if (v) v[m.key] = r.n;
      }
      t.today = distinct(m.key, today, today);
      t.last7 = distinct(m.key, d7, today);
      t.prev7 = distinct(m.key, p7from, p7to);
      t.last30 = distinct(m.key, d30, today);
      t.all = distinct(m.key, '0000', '9999');
    }

    const gauges: Record<string, number> = {};
    for (const m of this.metrics.filter((x) => x.kind === 'gauge')) {
      try {
        const v = this.gauges.get(m.key)?.();
        if (typeof v === 'number' && Number.isFinite(v)) gauges[m.key] = v;
      } catch (error) {
        this.log('analytics gauge failed', { key: m.key, error: String(error) });
      }
    }

    const httpRows = new Map((this.db.prepare('SELECT * FROM http_days WHERE day >= ?').all(from) as { day: string; requests: number; e4xx: number; e5xx: number }[]).map((r) => [r.day, r]));
    const lat = new Map<string, number[]>();
    for (const r of this.db.prepare('SELECT day, bucket, n FROM http_latency WHERE day >= ?').all(from) as { day: string; bucket: number; n: number }[]) {
      const arr = lat.get(r.day) ?? new Array<number>(BUCKETS.length + 1).fill(0);
      arr[r.bucket] = r.n;
      lat.set(r.day, arr);
    }
    const http: HttpDay[] = dates.map((date) => {
      const r = httpRows.get(date);
      const h = lat.get(date);
      return { date, requests: r?.requests ?? 0, e4xx: r?.e4xx ?? 0, e5xx: r?.e5xx ?? 0, p50: h ? percentile(h, 0.5) : 0, p95: h ? percentile(h, 0.95) : 0 };
    });

    return {
      app: this.app,
      generatedAt: new Date(nowMs).toISOString(),
      metrics: this.metrics,
      days: dates.map((date) => ({ date, values: perDay.get(date)! })),
      totals,
      gauges,
      http: { days: http },
    };
  }

  close(): void {
    this.safe(() => this.db.close());
  }
}

/** Upper bound (ms) of the bucket holding the q-th request. */
function percentile(hist: number[], q: number): number {
  const total = hist.reduce((s, n) => s + n, 0);
  if (!total) return 0;
  const want = Math.ceil(total * q);
  let seen = 0;
  for (let i = 0; i < hist.length; i++) {
    seen += hist[i]!;
    if (seen >= want) return BUCKETS[i] ?? BUCKETS[BUCKETS.length - 1]! * 2;
  }
  return 0;
}
