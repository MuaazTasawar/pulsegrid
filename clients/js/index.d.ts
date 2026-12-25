export interface Position {
  lat: number;
  lon: number;
}

export interface Alert {
  id: string;
  center: Position;
  radius_meters: number;
  /** Corners as [lat, lon]; set when the area is one polygon. */
  polygon?: [number, number][];
  /** Set instead when it is several, or one across longitude 180. */
  polygons?: [number, number][][];
  severity: 'info' | 'warning' | 'critical';
  title: string;
  message: string;
  /** What title and message are in, if known. */
  language?: string;
  /** Only for a device that did not name a language. */
  translations?: Record<string, { title: string; message: string }>;
  created_at: string;
  expires_at?: string;
  revision?: number;
  updated_at?: string;
  /** The organisation it is for; absent when it is for every device. */
  org?: string;
}

/** Where the device's state is kept between runs. */
export interface Store {
  /** What was saved last, or null. */
  load(): Promise<any> | any;
  /** `state` is plain JSON data and holds the device's token: keep it private. */
  save(state: any): Promise<void> | void;
}

export type Status =
  /** Registering, or opening a connection. */
  | 'connecting'
  /** Connected; missed alerts are still coming in. */
  | 'connected'
  /** Connected, and everything missed has arrived. */
  | 'up-to-date'
  /** Not connected; it tries again by itself. */
  | 'waiting'
  /** Not running: `stop` was called, or see `reason`. */
  | 'stopped';

export type StopReason =
  | 'stopped'
  /** Registration needs a valid enrolment key. */
  | 'enrolment-refused'
  /** An operator revoked this device. */
  | 'revoked'
  /** The token is no longer accepted: it expired, or the device was revoked or removed. */
  | 'unauthorized';

export interface StatusDetail {
  /** Set for 'stopped'. */
  reason?: StopReason;
  /** Set for 'waiting': how long until the next try. */
  retryInMs?: number;
}

export interface Options {
  /** The coordinator, such as https://alerts.example.org */
  url: string;
  /** Default: memory only, so the device registers anew at every start. */
  store?: Store;
  /** Sent when the device registers. */
  enrolmentKey?: string;
  /** Language tag such as 'ur' or 'pt-BR' to get alerts in. */
  language?: string;
  /**
   * A new alert, or a new revision of one. The alert counts as received once
   * this returns (or its promise resolves); if it throws, it comes again.
   */
  onAlert(alert: Alert, info: { isUpdate: boolean }): unknown;
  /** An alert the device was given earlier was called off. */
  onCancelled?(alert: Alert, info: { cancelledAt: string; reason?: string }): unknown;
  /** An alert the device was given earlier has run out. */
  onExpired?(alert: Alert): unknown;
  onStatus?(status: Status, detail: StatusDetail): void;
  /** Something failed that is being dealt with, or a handler threw. For logs. */
  onError?(error: unknown): void;
  /** Default: the global ones. */
  fetch?: typeof fetch;
  WebSocket?: any;
}

export class PulseGridDevice {
  constructor(options: Options);
  /** Where it stands; also given to `onStatus`. */
  readonly status: Status;
  /** Set once registered. */
  readonly deviceId: string | null;
  /** The alerts that apply now, oldest first. */
  readonly activeAlerts: Alert[];
  /**
   * Registers if needed, connects, and stays connected until `stop`. Resolves
   * once running, not once connected. `position` is needed the first time.
   */
  start(position?: Position): Promise<void>;
  /** Disconnects. `start` can be called again. */
  stop(): Promise<void>;
  /**
   * Tells the server where the device is now. False: it could not be sent yet
   * and will be as soon as possible.
   */
  moveTo(position: Position): Promise<boolean>;
  /** Tries now instead of waiting, for when the network is known to be back. */
  reconnectNow(): void;
  /** Removes the device from the server and forgets it here. */
  deregister(): Promise<void>;
  /** Forgets the registration here, so that the next `start` makes a new one. */
  forget(): Promise<void>;
}

/** Keeps the state in memory only. */
export function memoryStore(): Store;

/** A request the server refused, or that got no answer (`status` 0). */
export class PulseGridError extends Error {
  readonly status: number;
}
