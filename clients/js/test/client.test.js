// The client against a pretend server, with short times. The same client
// against the real services: tests/client_test.rs.

import assert from 'node:assert/strict';
import { mkdtemp, readdir, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, test } from 'node:test';

import { PulseGridDevice, isNewer, memoryStore } from '../index.js';
import { fileStore } from '../file-store.js';

const HERE = { lat: 24.86, lon: 67 };
const TIMING = {
  requestTimeout: 200, openTimeout: 200, handlerTimeout: 100,
  firstRetry: 5, longestRetry: 20, reconnectSpread: 2,
  pingEvery: 20, silenceLimit: 60,
  firstRedelivery: 30, longestRedelivery: 60, renewRetry: 10,
};

async function until(condition, what = String(condition)) {
  for (let i = 0; i < 400; i += 1) {
    if (await condition()) return;
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  assert.fail('never: ' + what);
}
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

let running = [];
afterEach(async () => {
  await Promise.all(running.map((device) => device.stop()));
  running = [];
});

// A coordinator and a worker in one: answers requests, hands out sockets.
class Server {
  requests = [];
  sockets = [];
  pongs = true;
  replay = []; // frames sent to each new connection before `replay_complete`
  completes = true;
  answers = {}; // 'METHOD /path' -> function giving [status, body, headers]
  #defaults = {
    'POST /devices/register': () =>
      [200, { device_id: 'dev-1', token: 'token-1', token_expires_in_secs: 3600 }],
    'POST /devices/ws-ticket': () => [200, { ws_url: 'ws://worker', ticket: 'tick' }],
    'PUT /devices/location': () => [200, {}],
    'POST /devices/token': () => [200, { token: 'token-2', token_expires_in_secs: 3600 }],
    'DELETE /devices/me': () => [204],
  };

  fetch = async (url, { method, headers, body }) => {
    const route = `${method} ${new URL(url).pathname}`;
    this.requests.push({ route, headers, body: body && JSON.parse(body) });
    const [status, answer, extra] = (this.answers[route] ?? this.#defaults[route])();
    return new Response(status === 204 ? null : JSON.stringify(answer), { status, headers: extra });
  };

  asked(route) { return this.requests.filter((r) => r.route === route); }

  get socket() { return this.sockets.at(-1); }

  WebSocket = ((server) => class {
    readyState = 0;
    acks = [];
    constructor(url) {
      this.url = url;
      server.sockets.push(this);
      setTimeout(() => {
        if (this.readyState !== 0) return;
        this.readyState = 1;
        this.onopen?.();
        for (const frame of server.replay) this.give(frame);
        if (server.completes) this.give({ type: 'replay_complete', replayed: 0 });
      }, 1);
    }
    // Alerts travel as binary frames, everything else as text.
    give(frame) {
      const text = JSON.stringify(frame);
      this.onmessage?.({ data: frame.type ? text : new TextEncoder().encode(text).buffer });
    }
    send(text) {
      const message = JSON.parse(text);
      if (message.type === 'ack') this.acks.push([message.alert_id, message.created_at]);
      if (message.type === 'ping' && server.pongs) this.give({ type: 'pong' });
    }
    close() { this.readyState = 3; }
    drop() { this.readyState = 3; this.onclose?.(); }
  })(this);
}

function setUp(server, options = {}) {
  const seen = { alerts: [], cancelled: [], expired: [], statuses: [], errors: [] };
  const device = new PulseGridDevice({
    url: 'https://alerts.test/',
    fetch: server.fetch,
    WebSocket: server.WebSocket,
    timing: { ...TIMING, ...options.timing },
    onAlert: (alert, { isUpdate }) => { seen.alerts.push([alert.id, alert.revision ?? 1, isUpdate]); },
    onCancelled: (alert, info) => { seen.cancelled.push([alert.id, info.reason]); },
    onExpired: (alert) => { seen.expired.push(alert.id); },
    onStatus: (status, detail) => { seen.statuses.push([status, detail.reason]); },
    onError: (error) => { seen.errors.push(error.message); },
    ...Object.fromEntries(Object.entries(options).filter(([name]) => name !== 'timing')),
  });
  running.push(device);
  return { device, seen };
}

const at = (second) => `2026-12-23T10:00:${String(second).padStart(2, '0')}.000001Z`;
const alert = (id, second, more = {}) =>
  ({ id, title: id, message: 'm', severity: 'info', created_at: at(second), ...more });

test('registers once, connects in its language and acknowledges what the app handled', async () => {
  const server = new Server();
  const store = memoryStore();
  const { device, seen } = setUp(server, { store, language: 'pt-BR', enrolmentKey: 'pgek_x' });
  await assert.rejects(device.start(), RangeError);
  await device.start(HERE);
  await until(() => device.status === 'up-to-date');
  const [registration] = server.asked('POST /devices/register');
  assert.deepEqual(registration.body, HERE);
  assert.equal(registration.headers['x-enrolment-key'], 'pgek_x');
  assert.equal(server.socket.url, 'ws://worker/connect/dev-1?ticket=tick&lang=pt-BR');

  server.socket.give(alert('a', 1));
  await until(() => server.socket.acks.length === 1);
  assert.deepEqual(server.socket.acks, [['a', at(1)]]);
  assert.deepEqual(seen.alerts, [['a', 1, false]]);
  await device.stop();
  assert.equal(device.status, 'stopped');

  // The next run knows who it is and what it was given.
  const again = setUp(server, { store });
  server.replay = [alert('a', 1)];
  await again.device.start();
  await until(() => server.socket.acks.length === 1);
  assert.equal(server.asked('POST /devices/register').length, 1);
  assert.deepEqual(again.seen.alerts, []);
  assert.deepEqual(again.device.activeAlerts.map((a) => a.id), ['a']);
});

test('acknowledges nothing until the replay is complete, then only the newest', async () => {
  const server = new Server();
  server.completes = false;
  server.replay = [alert('live', 9), alert('missed', 3)];
  const { device, seen } = setUp(server);
  await device.start(HERE);
  await until(() => seen.alerts.length === 2);
  assert.deepEqual(server.socket.acks, []);
  assert.equal(device.status, 'connected');
  server.socket.give({ type: 'replay_complete', replayed: 1 });
  await until(() => server.socket.acks.length > 0);
  assert.deepEqual(server.socket.acks, [['live', at(9)]]);
});

test('an alert the app could not handle comes again and holds back nothing else', async () => {
  const server = new Server();
  let broken = true;
  const given = [];
  const { device } = setUp(server, {
    onAlert: async ({ id }) => {
      if (id === 'hard' && broken) throw new Error('disk full');
      given.push(id);
    },
  });
  await device.start(HERE);
  await until(() => device.status === 'up-to-date');
  const first = server.socket;
  server.replay = [alert('hard', 1), alert('easy', 2)];
  for (const frame of server.replay) first.give(frame);
  await until(() => given.length === 1);
  assert.deepEqual(given, ['easy']);
  broken = false;
  await until(() => given.length === 2);
  assert.deepEqual(given, ['easy', 'hard']);
  assert.deepEqual(first.acks, []);
  assert.notEqual(server.socket, first);
  await until(() => server.socket.acks.length === 1);
  assert.deepEqual(server.socket.acks, [['easy', at(2)]]);
});

test('a handler that never ends, or a store that fails, is not acknowledged', async () => {
  const server = new Server();
  const store = memoryStore();
  const { device, seen } = setUp(server, {
    store: { load: store.load, save: (s) => { if (s.alerts.length) throw new Error('no space'); } },
    onAlert: ({ id }) => (id === 'stuck' ? new Promise(() => {}) : undefined),
    timing: { firstRedelivery: 5000, longestRedelivery: 5000 },
  });
  await device.start(HERE);
  await until(() => device.status === 'up-to-date');
  server.socket.give(alert('stuck', 1));
  server.socket.give(alert('unsaved', 2));
  await until(() => seen.errors.includes('no space'));
  assert.ok(seen.errors.includes('the handler took too long'));
  assert.deepEqual(server.socket.acks, []);
});

test('updates, copies, cancellations and expiry', async () => {
  const server = new Server();
  const { device, seen } = setUp(server);
  await device.start(HERE);
  await until(() => device.status === 'up-to-date');
  const { socket } = server;
  const update = alert('a', 1, { revision: 2, updated_at: at(5) });
  socket.give(alert('a', 1));
  socket.give(update);
  socket.give(update);
  socket.give(alert('a', 1)); // older than what it has
  socket.give({ type: 'alert_cancelled', alert_id: 'a', cancelled_at: at(6), reason: 'over' });
  socket.give({ ...update, revision: 3 });
  socket.give({ type: 'alert_cancelled', alert_id: 'never seen', cancelled_at: at(7) });
  socket.give(alert('never seen', 2));
  const soon = new Date(Date.now() + 60).toISOString();
  socket.give(alert('short', 8, { expires_at: soon }));
  await until(() => seen.expired.length === 1);
  assert.deepEqual(seen.alerts, [['a', 1, false], ['a', 2, true], ['short', 1, false]]);
  assert.deepEqual(seen.cancelled, [['a', 'over']]);
  assert.deepEqual(seen.expired, ['short']);
  assert.deepEqual(device.activeAlerts, []);
  assert.deepEqual(socket.acks[1], ['a', at(5)]);
  assert.ok(socket.acks.some(([id, time]) => id === 'never seen' && time === at(7)));
});

test('comes back after a loss, a move of its shard, and a server that is down', async () => {
  const server = new Server();
  const { device, seen } = setUp(server);
  await device.start(HERE);
  await until(() => device.status === 'up-to-date');
  server.socket.drop();
  await until(() => server.sockets.length === 2 && device.status === 'up-to-date');
  server.socket.give({ type: 'shard_moved', shard_prefix: 'tkrt' });
  await until(() => server.sockets.length === 3 && device.status === 'up-to-date');

  let tries = 0;
  server.answers['POST /devices/ws-ticket'] = () => {
    tries += 1;
    if (tries === 1) return [503, { error: 'down' }];
    if (tries === 2) return [200, { ws_url: null, ticket: 't' }];
    // A login page or a proxy on the way: not PulseGrid's word.
    if (tries === 3) return [401, 'please sign in'];
    if (tries === 4) return [404, {}];
    return [200, { ws_url: 'ws://worker', ticket: 't' }];
  };
  server.socket.drop();
  await until(() => server.sockets.length === 4 && device.status === 'up-to-date');
  assert.ok(!seen.statuses.some(([status]) => status === 'stopped'));
});

test('notices a connection that died without closing', async () => {
  const server = new Server();
  const { device } = setUp(server);
  await device.start(HERE);
  await until(() => device.status === 'up-to-date');
  await pause(150);
  assert.equal(server.sockets.length, 1, 'a quiet but working connection stays');
  server.pongs = false;
  await until(() => server.sockets.length > 1);
});

test('a server that does not answer pings is not taken for dead', async () => {
  const server = new Server();
  server.pongs = false;
  const { device } = setUp(server);
  await device.start(HERE);
  await until(() => device.status === 'up-to-date');
  await pause(200);
  assert.equal(server.sockets.length, 1);
});

test('stops for good when it is no longer accepted', async () => {
  for (const [prepare, reason] of [
    [(s) => { s.answers['POST /devices/ws-ticket'] = () => [401, { error: 'unauthorized' }]; }, 'unauthorized'],
    [(s) => { s.answers['POST /devices/register'] = () => [401, { error: 'key' }]; }, 'enrolment-refused'],
    [(s) => { s.replay = [{ type: 'revoked' }]; }, 'revoked'],
  ]) {
    const server = new Server();
    prepare(server);
    const { device, seen } = setUp(server);
    await device.start(HERE);
    await until(() => device.status === 'stopped');
    assert.deepEqual(seen.statuses.at(-1), ['stopped', reason]);
    const { length } = server.requests;
    await pause(50);
    assert.equal(server.requests.length, length);
  }
});

test('tells the server where it is, later if it must', async () => {
  const server = new Server();
  const { device } = setUp(server);
  await device.start(HERE);
  await until(() => device.status === 'up-to-date');
  assert.equal(await device.moveTo({ lat: 25, lon: 67 }), true);
  server.answers['PUT /devices/location'] = () => [503, { error: 'down' }];
  assert.equal(await device.moveTo({ lat: 26, lon: 67 }), false);
  delete server.answers['PUT /devices/location'];
  await until(() => server.asked('PUT /devices/location').length >= 3);
  assert.deepEqual(server.asked('PUT /devices/location').at(-1).body, { lat: 26, lon: 67 });
  await assert.rejects(device.moveTo({ lat: 91, lon: 0 }), RangeError);
});

test('renews its token halfway, and copes with a server that cannot', async () => {
  const server = new Server();
  server.answers['POST /devices/register'] = () =>
    [200, { device_id: 'dev-1', token: 'token-1', token_expires_in_secs: 0.05 }];
  server.answers['POST /devices/token'] = () => [404, {}];
  const { device } = setUp(server);
  await device.start(HERE);
  await until(() => server.asked('POST /devices/token').length > 0);
  assert.equal(device.status, 'up-to-date');
  delete server.answers['POST /devices/token'];
  await until(async () => {
    await device.moveTo({ lat: 25, lon: 67 + Math.random() });
    return server.requests.at(-1).headers.authorization === 'Bearer token-2';
  });
  assert.equal(server.sockets.length, 1, 'without a new connection');
});

test('reconnectNow cuts the wait short', async () => {
  const server = new Server();
  server.answers['POST /devices/register'] = () => [429, { error: 'slow down' }, { 'retry-after': '60' }];
  const { device } = setUp(server);
  await device.start(HERE);
  await until(() => device.status === 'waiting');
  await pause(60);
  assert.equal(server.requests.length, 1);
  delete server.answers['POST /devices/register'];
  device.reconnectNow();
  await until(() => device.status === 'up-to-date');
});

test('deregistering forgets everything', async () => {
  const server = new Server();
  const store = memoryStore();
  const { device } = setUp(server, { store });
  await device.start(HERE);
  await until(() => device.status === 'up-to-date');
  await device.deregister();
  assert.equal(server.asked('DELETE /devices/me').length, 1);
  assert.equal(device.deviceId, null);
  assert.equal(store.load().token, undefined);
  await device.start();
  await until(() => server.asked('POST /devices/register').length === 2);
});

test('the file store keeps the last state and leaves no other file', async () => {
  const folder = await mkdtemp(join(tmpdir(), 'pulsegrid-client-'));
  const store = fileStore(join(folder, 'device.json'));
  assert.equal(await store.load(), null);
  await store.save({ token: 'a' });
  await store.save({ token: 'سیلاب' });
  assert.deepEqual(await store.load(), { token: 'سیلاب' });
  assert.deepEqual(await readdir(folder), ['device.json']);
  await rm(folder, { recursive: true });
});

test('times are compared to the microsecond', () => {
  assert.ok(isNewer('2026-12-23T10:00:00.000002Z', '2026-12-23T10:00:00.000001Z'));
  assert.ok(isNewer('2026-12-23T10:00:00.5Z', '2026-12-23T10:00:00Z'));
  assert.ok(!isNewer('2026-12-23T10:00:00Z', '2026-12-23T10:00:00.5Z'));
  assert.ok(isNewer('2026-12-23T10:00:01Z', '2026-12-23T10:00:00.999999Z'));
  assert.ok(!isNewer('2026-12-23T10:00:00Z', '2026-12-23T10:00:00Z'));
});
