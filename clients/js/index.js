// PulseGrid device client. No dependencies; needs `fetch`, `WebSocket` and
// `TextDecoder`, which Node 22+, browsers and current React Native have.
//
// What it takes care of, so that an app does not lose a warning:
// - An alert is acknowledged only after the app's handler finished and the
//   state was saved. Until then the server sends it again.
// - While missed alerts are still coming in, newer ones can overtake them.
//   Acknowledging those would tell the server that the older ones had
//   arrived too, so acknowledgements wait until the replay is complete.
// - A dead connection does not always look closed, so it is tested.

const DEFAULT_TIMING = {
  requestTimeout: 15_000,
  openTimeout: 15_000,
  handlerTimeout: 30_000,
  // Between tries: random in the upper half of a delay that doubles.
  firstRetry: 1_000,
  longestRetry: 60_000,
  // After a connection that worked: random up to this, so that devices that
  // lost the same worker do not come back all at once.
  reconnectSpread: 1_000,
  pingEvery: 30_000,
  silenceLimit: 75_000,
  // Until an alert the app failed to handle is fetched again; doubles.
  firstRedelivery: 30_000,
  longestRedelivery: 600_000,
  renewRetry: 3_600_000,
};
// The longest delay setTimeout takes is about 24.8 days.
const LONGEST_TIMER = 86_400_000;
// Alerts that are over are remembered so that a late copy is not shown again.
const MAX_REMEMBERED = 500;

export class PulseGridError extends Error {
  constructor(message, status = 0, retryAfterMs = 0) {
    super(message);
    this.name = 'PulseGridError';
    this.status = status;
    // Whether PulseGrid itself said so, and not a proxy or a login page on
    // the way. Only its own word is reason enough to give up.
    this.refused = false;
    this.retryAfterMs = retryAfterMs;
  }
}

// Ends the run: trying again would not help.
class Fatal extends Error {
  constructor(reason) {
    super(reason);
    this.reason = reason;
  }
}

export function memoryStore() {
  let saved = null;
  return {
    load: () => (saved === null ? null : JSON.parse(saved)),
    save: (state) => { saved = JSON.stringify(state); },
  };
}

function checkPosition(position) {
  const { lat, lon } = position ?? {};
  if (!(Math.abs(lat) <= 90 && Math.abs(lon) <= 180)) {
    throw new RangeError('a position needs lat from -90 to 90 and lon from -180 to 180');
  }
  return { lat, lon };
}

// Server times have microseconds, which Date drops.
function timeKey(text) {
  const [, seconds, fraction = '', zone] = /^(.*?)(?:\.(\d+))?(Z|[+-]\d\d:\d\d)$/.exec(text);
  return [Date.parse(seconds + zone), Number(fraction.padEnd(9, '0').slice(0, 9))];
}

export function isNewer(a, b) {
  const [aSeconds, aFraction] = timeKey(a);
  const [bSeconds, bFraction] = timeKey(b);
  return aSeconds === bSeconds ? aFraction > bFraction : aSeconds > bSeconds;
}

export class PulseGridDevice {
  #options;
  #timing;
  #state = null;
  #alerts = new Map(); // id -> { alert, revision, ended: null | 'cancelled' | 'expired' }
  #status = 'stopped';
  #running = null; // the promise of the run in progress
  #stopping = false;
  #wake = null; // ends the wait in progress
  #connection = null;
  // Everything the app is told goes through this queue, one at a time.
  #queue = Promise.resolve();
  #saving = Promise.resolve();
  #sendingPosition = null;
  #expiryTimer = null;
  #redeliveries = 0;
  #renewNotBefore = 0;

  constructor(options) {
    const defaults = {
      store: memoryStore(),
      fetch: globalThis.fetch?.bind(globalThis),
      WebSocket: globalThis.WebSocket,
    };
    this.#options = { ...defaults, ...options };
    this.#options.url = String(new URL(options.url)).replace(/\/+$/, '');
    this.#timing = { ...DEFAULT_TIMING, ...options.timing };
    if (typeof options.onAlert !== 'function') throw new TypeError('onAlert is required');
    if (!this.#options.fetch || !this.#options.WebSocket) {
      throw new TypeError('no fetch or WebSocket here (Node 22 or later has both)');
    }
  }

  get status() { return this.#status; }

  get deviceId() { return this.#state?.deviceId ?? null; }

  get activeAlerts() {
    const now = Date.now();
    return [...this.#alerts.values()]
      .filter((known) => !known.ended && !(Date.parse(known.alert.expires_at) <= now))
      .map((known) => known.alert);
  }

  async start(position) {
    const checked = position && checkPosition(position);
    if (this.#running && !this.#stopping) throw new Error('already started');
    await this.#running;
    await this.#load();
    if (checked) {
      const { lat, lon } = this.#state.position ?? {};
      if (lat !== checked.lat || lon !== checked.lon) this.#setPosition(checked);
    }
    if (!this.#state.position) throw new RangeError('the first start needs a position');
    this.#stopping = false;
    this.#scheduleExpiry();
    this.#running = this.#run().finally(() => { this.#running = null; });
  }

  async stop() {
    if (!this.#running) return;
    this.#stopping = true;
    this.#wake?.();
    this.#connection?.end('stopped');
    await this.#running;
    clearTimeout(this.#expiryTimer);
    await this.#queue;
    await this.#saving;
  }

  async moveTo(position) {
    const checked = checkPosition(position);
    await this.#load();
    this.#setPosition(checked);
    try {
      await this.#save();
      if (!this.#state.token) return false; // registering will tell it
      await this.#sendPosition();
      return true;
    } catch (error) {
      this.#afterBackgroundFailure(error);
      return false;
    }
  }

  reconnectNow() {
    this.#wake?.();
    this.#connection?.check();
  }

  async deregister() {
    await this.stop();
    await this.#load();
    if (this.#state.token) {
      await this.#request('DELETE', '/devices/me').catch((error) => {
        if (!error.refused) throw error; // else it is gone already
      });
    }
    await this.forget();
  }

  async forget() {
    if (this.#running) throw new Error('stop first');
    await this.#load();
    const { position } = this.#state;
    this.#state = { version: 1, position };
    this.#alerts.clear();
    await this.#save();
  }

  // ----------------------------------------------------------------- state

  async #load() {
    if (this.#state) return;
    const saved = await this.#options.store.load();
    if (this.#state) return; // a second call got here first
    const { alerts = [], ...state } = saved ?? {};
    this.#state = { version: 1, ...state };
    for (const [id, known] of alerts) this.#alerts.set(id, known);
  }

  #save() {
    // One at a time and in order, each with the state as it then is.
    const saved = this.#saving.then(() =>
      this.#options.store.save({ ...this.#state, alerts: [...this.#alerts] }));
    this.#saving = saved.catch(() => {});
    return saved;
  }

  #setPosition(position) {
    this.#state.position = position;
    this.#state.positionSent = false;
  }

  #setStatus(status, detail = {}) {
    this.#status = status;
    this.#tell(() => this.#options.onStatus?.(status, detail));
  }

  #report(error) {
    try {
      this.#options.onError?.(error);
    } catch { /* nobody left to tell */ }
  }

  #tell(callback) {
    try {
      callback();
    } catch (error) {
      this.#report(error);
    }
  }

  // -------------------------------------------------------------- requests

  async #request(method, path, { json, headers = {} } = {}) {
    // Not AbortSignal.timeout: React Native does not have it.
    const abort = new AbortController();
    const timer = setTimeout(() => abort.abort(), this.#timing.requestTimeout);
    try {
      const response = await this.#options.fetch(this.#options.url + path, {
        method,
        signal: abort.signal,
        headers: {
          ...(this.#state.token && { authorization: 'Bearer ' + this.#state.token }),
          ...(json && { 'content-type': 'application/json' }),
          ...headers,
        },
        ...(json && { body: JSON.stringify(json) }),
      });
      if (!response.ok) {
        const seconds = Number(response.headers.get('retry-after'));
        const said = (await response.json().catch(() => null))?.error;
        const error = new PulseGridError(
          `${method} ${path} answered ${response.status}${said ? ': ' + said : ''}`,
          response.status,
          seconds > 0 ? seconds * 1000 : 0,
        );
        // 404: the device was removed.
        error.refused = typeof said === 'string' && [401, 404].includes(response.status);
        throw error;
      }
      return response.status === 204 ? null : await response.json();
    } catch (error) {
      if (error instanceof PulseGridError) throw error;
      throw new PulseGridError(`${method} ${path} got no answer: ${error.message}`);
    } finally {
      clearTimeout(timer);
    }
  }

  #keepToken({ token, token_expires_in_secs: seconds }) {
    if (!token) throw new PulseGridError('the answer has no token');
    this.#state.token = token;
    // Renewed halfway, which leaves the other half for a device that is
    // switched off. Unknown: a server that cannot renew tokens.
    this.#state.renewAt = seconds ? Date.now() + seconds * 500 : null;
  }

  async #register() {
    const { position } = this.#state;
    const { enrolmentKey } = this.#options;
    let answer;
    try {
      answer = await this.#request('POST', '/devices/register', {
        json: position,
        headers: enrolmentKey ? { 'x-enrolment-key': enrolmentKey } : {},
      });
    } catch (error) {
      if (error.refused) throw new Fatal('enrolment-refused');
      throw error;
    }
    this.#keepToken(answer);
    this.#state.deviceId = answer.device_id;
    if (this.#state.position === position) this.#state.positionSent = true;
    await this.#save();
  }

  // Sends the newest position; moves made meanwhile share the request.
  #sendPosition() {
    this.#sendingPosition ??= (async () => {
      while (!this.#state.positionSent) {
        const { position } = this.#state;
        await this.#request('PUT', '/devices/location', { json: position });
        if (this.#state.position === position) this.#state.positionSent = true;
        await this.#save();
      }
    })().finally(() => { this.#sendingPosition = null; });
    return this.#sendingPosition;
  }

  async #renewToken() {
    const now = Date.now();
    const { renewAt } = this.#state;
    if (!renewAt || now < renewAt || now < this.#renewNotBefore) return;
    this.#renewNotBefore = now + this.#timing.renewRetry;
    this.#keepToken(await this.#request('POST', '/devices/token'));
    await this.#save();
  }

  // What was missed is made up for on the next ping or the next connection.
  #afterBackgroundFailure(error) {
    this.#report(error);
    // Connecting again finds out whether that is final.
    if (error.refused) this.#connection?.end('unauthorized');
  }

  // ------------------------------------------------------------ connection

  async #run() {
    let failures = 0;
    while (!this.#stopping) {
      let retryAfterMs = 0;
      try {
        this.#setStatus('connecting');
        const worked = await this.#connect();
        failures = worked ? 0 : failures + 1;
      } catch (error) {
        if (error instanceof Fatal) {
          this.#stopping = true;
          clearTimeout(this.#expiryTimer);
          this.#setStatus('stopped', { reason: error.reason });
          return;
        }
        failures += 1;
        retryAfterMs = error.retryAfterMs ?? 0;
        this.#report(error);
      }
      if (this.#stopping) break;
      const { firstRetry, longestRetry, reconnectSpread } = this.#timing;
      const longest = Math.min(longestRetry, firstRetry * 2 ** Math.min(failures - 1, 20));
      const retryInMs = failures === 0
        ? Math.random() * reconnectSpread
        : Math.max(retryAfterMs, longest * (0.5 + Math.random() / 2));
      this.#setStatus('waiting', { retryInMs: Math.round(retryInMs) });
      await this.#wait(retryInMs);
    }
    this.#setStatus('stopped', { reason: 'stopped' });
  }

  #wait(ms) {
    return new Promise((resolve) => {
      const timer = setTimeout(resolve, ms);
      this.#wake = () => { clearTimeout(timer); resolve(); };
    }).finally(() => { this.#wake = null; });
  }

  // One connection, from ticket to end. True if the device caught up on it.
  async #connect() {
    if (!this.#state.token) await this.#register();
    let ticket;
    try {
      if (!this.#state.positionSent) await this.#sendPosition();
      await this.#renewToken().catch((error) => {
        if (error.refused && error.status === 401) throw error;
        this.#report(error); // 404: a server that cannot renew tokens
      });
      ticket = await this.#request('POST', '/devices/ws-ticket');
    } catch (error) {
      if (error.refused) throw new Fatal('unauthorized');
      throw error;
    }
    if (!ticket.ws_url) throw new PulseGridError('no worker serves this area right now');
    if (this.#stopping) return true;

    let url = `${ticket.ws_url}/connect/${this.#state.deviceId}` +
      `?ticket=${encodeURIComponent(ticket.ticket)}`;
    if (this.#options.language) url += '&lang=' + encodeURIComponent(this.#options.language);
    const connection = new Connection(new this.#options.WebSocket(url), this.#timing);
    this.#connection = connection;
    connection.onOpen = () => this.#setStatus('connected');
    connection.onFrame = (data) => this.#enqueue(() => this.#onFrame(connection, data));
    connection.onPing = () => {
      this.#renewToken().catch((error) => this.#afterBackgroundFailure(error));
      if (!this.#state.positionSent) {
        this.#sendPosition().catch((error) => this.#afterBackgroundFailure(error));
      }
    };
    const reason = await connection.ended;
    this.#connection = null;
    // What did arrive is dealt with before the next connection.
    await this.#queue;
    if (connection.revoked) throw new Fatal('revoked');
    if (!connection.caughtUp && !this.#stopping) {
      this.#report(new PulseGridError(`the connection ended early: ${reason}`));
    }
    return connection.caughtUp;
  }

  // ---------------------------------------------------------------- frames

  #enqueue(task) {
    this.#queue = this.#queue.then(task).catch((error) => this.#report(error));
  }

  async #onFrame(connection, data) {
    if (typeof data !== 'string') {
      const bytes = data.arrayBuffer ? await data.arrayBuffer() : data;
      await this.#onAlert(connection, JSON.parse(new TextDecoder().decode(bytes)));
      return;
    }
    const message = JSON.parse(data);
    switch (message.type) {
      case 'alert_cancelled':
        await this.#onCancelled(connection, message);
        break;
      case 'replay_complete':
        connection.caughtUp = true;
        if (!connection.holding) {
          this.#redeliveries = 0;
          if (connection.newest) connection.send(connection.newest);
        }
        if (this.#connection === connection) this.#setStatus('up-to-date');
        break;
      case 'shard_changed':
      case 'shard_moved':
        connection.end(message.type);
        break;
      case 'revoked':
        connection.revoked = true;
        connection.end('revoked');
        break;
      default: // a pong, or something newer than this client
    }
  }

  async #onAlert(connection, alert) {
    const known = this.#alerts.get(alert.id);
    const revision = alert.revision ?? 1;
    if (!known || (known.ended !== 'cancelled' && revision > known.revision)) {
      const isUpdate = Boolean(known);
      if (!await this.#handle(() => this.#options.onAlert(alert, { isUpdate }))) {
        this.#hold(connection);
        return;
      }
      await this.#remember(connection, alert.id, { alert, revision, ended: null });
    }
    this.#acknowledge(connection, alert.id, alert.updated_at ?? alert.created_at);
  }

  async #onCancelled(connection, { alert_id: id, cancelled_at: cancelledAt, reason }) {
    const known = this.#alerts.get(id);
    if (known?.ended !== 'cancelled') {
      if (known && !known.ended) {
        const info = { cancelledAt, ...(reason && { reason }) };
        if (!await this.#handle(() => this.#options.onCancelled?.(known.alert, info))) {
          this.#hold(connection);
          return;
        }
      }
      // One this device was never given is noted too: a copy may come later.
      await this.#remember(connection, id, { revision: 0, ended: 'cancelled' });
    }
    this.#acknowledge(connection, id, cancelledAt);
  }

  // Runs one of the app's handlers. False if it failed or took too long:
  // one alert must not keep back all that follow.
  async #handle(handler) {
    let timer;
    try {
      const late = new Promise((_, reject) => {
        timer = setTimeout(
          () => reject(new Error('the handler took too long')),
          this.#timing.handlerTimeout,
        );
      });
      await Promise.race([(async () => handler())(), late]);
      return true;
    } catch (error) {
      this.#report(error);
      return false;
    } finally {
      clearTimeout(timer);
    }
  }

  async #remember(connection, id, known) {
    this.#alerts.delete(id); // to the end: newest last
    this.#alerts.set(id, known);
    let over = [...this.#alerts].filter(([, k]) => k.ended).length - MAX_REMEMBERED;
    for (const [old, k] of this.#alerts) {
      if (over <= 0) break;
      if (k.ended) { this.#alerts.delete(old); over -= 1; }
    }
    this.#scheduleExpiry();
    try {
      await this.#save();
    } catch (error) {
      this.#report(error);
      this.#hold(connection);
    }
  }

  // Something was not handled or not saved. Nothing more is acknowledged on
  // this connection, and after a while a new one fetches it again.
  #hold(connection) {
    if (connection.holding) return;
    connection.holding = true;
    const { firstRedelivery, longestRedelivery } = this.#timing;
    const delay = Math.min(longestRedelivery, firstRedelivery * 2 ** this.#redeliveries);
    this.#redeliveries = Math.min(this.#redeliveries + 1, 20);
    connection.endAfter(delay, 'fetching an alert again');
  }

  #acknowledge(connection, id, at) {
    if (connection.holding) return;
    const ack = { type: 'ack', alert_id: id, created_at: at };
    if (connection.caughtUp) {
      connection.send(ack);
    } else if (!connection.newest || isNewer(at, connection.newest.created_at)) {
      connection.newest = ack;
    }
  }

  // ---------------------------------------------------------------- expiry

  #scheduleExpiry() {
    clearTimeout(this.#expiryTimer);
    if (this.#stopping) return;
    let next = Infinity;
    for (const { alert, ended } of this.#alerts.values()) {
      if (!ended && alert.expires_at) next = Math.min(next, Date.parse(alert.expires_at));
    }
    if (next === Infinity) return;
    const delay = Math.min(LONGEST_TIMER, Math.max(0, next - Date.now()));
    this.#expiryTimer = setTimeout(() => this.#enqueue(() => this.#expire()), delay);
  }

  async #expire() {
    const now = Date.now();
    for (const known of [...this.#alerts.values()]) {
      if (known.ended || !(Date.parse(known.alert.expires_at) <= now)) continue;
      const { alert } = known;
      known.ended = 'expired';
      delete known.alert;
      await this.#handle(() => this.#options.onExpired?.(alert));
    }
    this.#scheduleExpiry();
    await this.#save();
  }
}

// One WebSocket. `ended` resolves once, with the reason, as soon as the
// connection is over or given up; it does not wait for the closing handshake,
// which on a dead network can take minutes.
class Connection {
  caughtUp = false;
  holding = false; // an alert was not handled: acknowledge nothing more
  revoked = false;
  newest = null; // the acknowledgement to send when the replay is complete
  onOpen = () => {};
  onFrame = () => {};
  onPing = () => {};
  #socket;
  #timing;
  #timers = [];
  #heardAt = Date.now();
  #answersPings = false; // servers before `ping` was added do not
  #resolve;

  constructor(socket, timing) {
    this.#socket = socket;
    this.#timing = timing;
    this.ended = new Promise((resolve) => { this.#resolve = resolve; });
    socket.binaryType = 'arraybuffer';
    const opening = setTimeout(() => this.end('no answer'), timing.openTimeout);
    this.#timers.push(opening);
    socket.onopen = () => {
      clearTimeout(opening);
      this.#heardAt = Date.now();
      this.#timers.push(setInterval(() => this.#ping(), timing.pingEvery));
      this.send({ type: 'ping' });
      this.onOpen();
    };
    socket.onmessage = ({ data }) => {
      this.#heardAt = Date.now();
      if (data === '{"type":"pong"}') this.#answersPings = true;
      else this.onFrame(data);
    };
    socket.onclose = () => this.end('closed');
    socket.onerror = () => this.end('failed');
  }

  send(message) {
    if (this.#socket.readyState === 1) this.#socket.send(JSON.stringify(message));
  }

  #ping() {
    if (this.#answersPings && Date.now() - this.#heardAt > this.#timing.silenceLimit) {
      this.end('silent');
      return;
    }
    this.send({ type: 'ping' });
    this.onPing();
  }

  // Finds out soon whether the connection still works.
  check() {
    if (!this.#answersPings) return;
    const asked = Date.now();
    this.send({ type: 'ping' });
    this.#timers.push(setTimeout(() => {
      if (this.#heardAt < asked) this.end('silent');
    }, this.#timing.openTimeout));
  }

  endAfter(ms, reason) {
    this.#timers.push(setTimeout(() => this.end(reason), ms));
  }

  end(reason) {
    for (const timer of this.#timers) clearTimeout(timer);
    const socket = this.#socket;
    socket.onopen = socket.onmessage = socket.onclose = null;
    socket.onerror = () => {}; // closing one that is still opening reports an error
    try {
      socket.close();
    } catch { /* already gone */ }
    this.#resolve(reason);
  }
}
