// A store for Node: the device's state as one JSON file.

import { open, readFile, rename } from 'node:fs/promises';

/**
 * Keeps the state in `path`. The file holds the device's token, so it is
 * created readable by its owner only.
 */
export function fileStore(path) {
  return {
    async load() {
      try {
        return JSON.parse(await readFile(path, 'utf8'));
      } catch (error) {
        if (error.code === 'ENOENT') return null;
        throw error;
      }
    },
    // Written beside the old file, flushed to the disk and then put in its
    // place, so a crash or a power cut leaves one of the two whole.
    async save(state) {
      const temporary = path + '.tmp';
      const file = await open(temporary, 'w', 0o600);
      try {
        await file.writeFile(JSON.stringify(state));
        await file.sync();
      } finally {
        await file.close();
      }
      await rename(temporary, path);
    },
  };
}
