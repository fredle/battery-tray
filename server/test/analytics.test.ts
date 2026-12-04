import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { Analytics, type MetricDef } from '../src/analytics.ts';

const DAY = 86_400_000;
const T0 = Date.UTC(2026, 11, 4, 12, 0, 0);
const METRICS: MetricDef[] = [
  { key: 'signups', label: 'Sign-ups', kind: 'counter' },
  { key: 'users', label: 'Active users', kind: 'active' },
  { key: 'rows', label: 'Rows', kind: 'gauge' },
];

function make(clock = { t: T0 }) {
  const a = new Analytics(':memory:', { app: 'demo', metrics: METRICS, now: () => clock.t, log: () => {} });
  return { a, clock };
}

test('counters add up per day and into the totals windows', () => {
  const { a, clock } = make();
  a.count('signups');
  a.count('signups', 2);
  clock.t = T0 - 3 * DAY;
  a.count('signups', 4);
  clock.t = T0 - 10 * DAY;
  a.count('signups', 8);
  clock.t = T0 - 40 * DAY;
  a.count('signups', 16);
  clock.t = T0;
  const r = a.report();
  assert.deepEqual(r.totals.signups, { today: 3, last7: 7, prev7: 8, last30: 15, all: 31 });
  assert.equal(r.days.at(-1)!.values.signups, 3);
});

test('active counts distinct ids per day and across windows, and stores only hashes', () => {
  const { a, clock } = make();
  a.active('users', 'alice');
  a.active('users', 'alice');
  a.active('users', 'bob');
  clock.t = T0 - 2 * DAY;
  a.active('users', 'alice');
  a.active('users', 'carol');
  clock.t = T0 - 20 * DAY;
  a.active('users', 'dave');
  clock.t = T0;
  const r = a.report();
  assert.equal(r.totals.users!.today, 2);
  assert.equal(r.totals.users!.last7, 3); // alice, bob, carol: alice is counted once
  assert.equal(r.totals.users!.last30, 4);
  assert.equal(r.days.at(-1)!.values.users, 2);
  assert.equal(r.days.at(-3)!.values.users, 2);
  const raw = (a as any).db.prepare('SELECT id FROM actives').all() as { id: string }[];
  assert.ok(raw.every((x) => !/alice|bob|carol|dave/.test(x.id) && x.id.length === 32));
});

test('report shape: 90 zero-filled days oldest first, gauges read at report time, bad gauges skipped', () => {
  const { a } = make();
  let rows = 5;
  a.gauge('rows', () => rows);
  let r = a.report();
  assert.equal(r.app, 'demo');
  assert.equal(r.days.length, 90);
  assert.equal(r.days[0]!.date, '2026-09-06');
  assert.equal(r.days.at(-1)!.date, '2026-12-04');
  assert.deepEqual(r.days[0]!.values, { signups: 0, users: 0 });
  assert.equal(r.http.days.length, 90);
  assert.deepEqual(r.http.days[0], { date: '2026-09-06', requests: 0, e4xx: 0, e5xx: 0, p50: 0, p95: 0 });
  assert.deepEqual(r.metrics, METRICS);
  assert.deepEqual(r.gauges, { rows: 5 });
  assert.equal(r.totals.rows, undefined);
  rows = 7;
  a.gauge('rows', () => {
    throw new Error('boom');
  });
  r = a.report();
  assert.deepEqual(r.gauges, {});
});

test('http metrics: requests, 4xx, 5xx and bucketed percentiles', () => {
  const { a } = make();
  for (let i = 0; i < 18; i++) a.request('GET', '/x', 200, 3);
  a.request('GET', '/x', 404, 40);
  a.request('GET', '/x', 500, 900);
  const today = a.report().http.days.at(-1)!;
  assert.equal(today.requests, 20);
  assert.equal(today.e4xx, 1);
  assert.equal(today.e5xx, 1);
  assert.equal(today.p50, 5);
  assert.equal(today.p95, 50);
  for (let i = 0; i < 5; i++) a.request('GET', '/x', 200, 700);
  assert.equal(a.report().http.days.at(-1)!.p95, 1000);
});

test('old data is pruned after keepDays and failures never throw', () => {
  const clock = { t: T0 - 500 * DAY };
  const a = new Analytics(':memory:', { app: 'demo', metrics: METRICS, now: () => clock.t, keepDays: 400, log: () => {} });
  a.count('signups');
  clock.t = T0;
  a.count('signups');
  assert.equal(a.report().totals.signups!.all, 1);
  a.close();
  assert.doesNotThrow(() => a.count('signups'));
  assert.doesNotThrow(() => a.active('users', 'x'));
  assert.doesNotThrow(() => a.request('GET', '/', 200, 1));
});

test('GET /internal/analytics: 404 without a token, 401 when wrong, 200 with the report; not self-counted', async () => {
  const { a } = make();
  const handler = a.wrap((req: any, res: any) => {
    if (a.serve(req, res, process.env.TEST_TOKEN)) return;
    res.writeHead(200).end('ok');
  });
  const server = createServer((req, res) => void handler(req, res));
  await new Promise<void>((r) => server.listen(0, '127.0.0.1', r));
  const base = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  try {
    delete process.env.TEST_TOKEN;
    assert.equal((await fetch(`${base}/internal/analytics`, { headers: { authorization: 'Bearer anything' } })).status, 404);
    process.env.TEST_TOKEN = 's3cret';
    assert.equal((await fetch(`${base}/internal/analytics`)).status, 401);
    assert.equal((await fetch(`${base}/internal/analytics`, { headers: { authorization: 'Bearer wrong' } })).status, 401);
    const ok = await fetch(`${base}/internal/analytics`, { headers: { authorization: 'Bearer s3cret' } });
    assert.equal(ok.status, 200);
    const body = (await ok.json()) as { app: string; days: unknown[] };
    assert.equal(body.app, 'demo');
    assert.equal(body.days.length, 90);
    assert.equal((await fetch(`${base}/other`)).status, 200);
    await new Promise((r) => setTimeout(r, 20));
    const today = a.report().http.days.at(-1)!;
    assert.equal(today.requests, 1); // only /other
  } finally {
    delete process.env.TEST_TOKEN;
    server.close();
  }
});
