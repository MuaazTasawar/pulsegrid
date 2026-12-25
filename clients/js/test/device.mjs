// A device for tests/client_test.rs, which starts it as a program of its own:
//   node device.mjs <coordinator url> <state file> <lat> <lon> [language]
// Prints what happens, one JSON array per line. On its input it takes
// `move <lat> <lon>` and `stop`.

import { createInterface } from 'node:readline';

import { PulseGridDevice } from '../index.js';
import { fileStore } from '../file-store.js';

const [url, path, lat, lon, language] = process.argv.slice(2);
const say = (...what) => console.log(JSON.stringify(what));

const device = new PulseGridDevice({
  url,
  language,
  store: fileStore(path),
  onAlert: (alert) => say('alert', alert.id, alert.title, alert.revision ?? 1),
  onCancelled: (alert, { reason }) => say('cancelled', alert.id, reason),
  onExpired: (alert) => say('expired', alert.id),
  onStatus: (status, { reason }) => say('status', status, reason ?? device.deviceId),
  onError: (error) => say('error', error.message),
});

createInterface({ input: process.stdin }).on('line', async (line) => {
  const [command, ...numbers] = line.split(' ');
  if (command === 'move') {
    const [toLat, toLon] = numbers.map(Number);
    say('moved', await device.moveTo({ lat: toLat, lon: toLon }));
  } else if (command === 'stop') {
    await device.stop();
    process.exit();
  }
});

await device.start({ lat: Number(lat), lon: Number(lon) });
