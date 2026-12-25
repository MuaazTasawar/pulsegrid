import type { Store } from './index.js';

/** Keeps the device's state in one JSON file (Node only). */
export function fileStore(path: string): Store;
