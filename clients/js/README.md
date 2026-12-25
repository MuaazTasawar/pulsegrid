# PulseGrid device client

Registers a device, keeps it connected, and hands your app each alert once. No dependencies. JavaScript modules with TypeScript types.

It is not published to npm. Copy this folder into your project, or install it from a checkout:

```powershell
npm install ../pulsegrid/clients/js
```

## Use

```js
import { PulseGridDevice } from 'pulsegrid-client';
import { fileStore } from 'pulsegrid-client/file-store'; // Node only

const device = new PulseGridDevice({
  url: 'https://alerts.example.org',
  store: fileStore('./device.json'),
  enrolmentKey: process.env.ENROLMENT_KEY, // if the server asks for one
  language: 'ur',                          // optional

  async onAlert(alert, { isUpdate }) { await show(alert); },
  async onCancelled(alert, { reason }) { await hide(alert.id); },
  async onExpired(alert) { await hide(alert.id); },
  onStatus(status, { reason }) { console.log(status, reason ?? ''); },
  onError(error) { console.warn(error.message); },
});

await device.start({ lat: 24.8607, lon: 67.0011 });
```

Later: `device.moveTo({ lat, lon })` when the device has moved, `device.activeAlerts` for the alerts that apply now, `device.stop()` to disconnect and `device.deregister()` to remove the device from the server. All options and methods are described in [`index.d.ts`](index.d.ts).

## What you need to know

- **An alert counts as received when `onAlert` has finished.** Return a promise that resolves once the alert is safely shown or stored. If it throws, or takes longer than 30 seconds, the alert comes again; alerts after it are not held up. So a handler can see the same alert twice if it failed half way.
- **Keep the state.** Without a `store` it is in memory, and the device registers as a new one at every start. A store is an object with `load()` and `save(state)`; `state` is plain JSON data. In React Native:

  ```js
  const store = {
    load: async () => JSON.parse(await AsyncStorage.getItem('pulsegrid')),
    save: (state) => AsyncStorage.setItem('pulsegrid', JSON.stringify(state)),
  };
  ```

  The state holds the device's token, which is its identity. Keep it as private as a password, in encrypted storage where the platform has it.
- **After a restart, show `device.activeAlerts` yourself.** Alerts the app handled before are not handed over again.
- **`stopped` with a reason needs you.** The client reconnects by itself after every other problem.

  | `reason` | Meaning | What to do |
  |---|---|---|
  | `enrolment-refused` | The enrolment key is missing or not valid | Start again with a good key |
  | `unauthorized` | The token expired (the device was off for weeks), or the device was removed or revoked | `await device.forget()`, then `start()`, to register as a new device |
  | `revoked` | An operator revoked the device | Tell the user |
- **Call `device.reconnectNow()` when the network comes back**, for example on the browser's `online` event. Otherwise it can take up to a minute.
- **Phones stop apps in the background.** Then no WebSocket works, this one included. The app gets what it missed when it runs again; waking it needs the platform's push service, which PulseGrid does not send to.
- **In a browser**, serve the page from the coordinator's origin or proxy the API through the page's: the API does not allow cross-origin requests.

## Tests

```powershell
npm test                                                       # here, against a pretend server
```

```powershell
cargo test -p integration-tests --test client_test             # in the repository, against the real services
```

Both are run with Node. The library has not been tried in a browser or in React Native yet.
