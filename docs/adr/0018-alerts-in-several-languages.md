# 0018. Alerts in several languages

[← All decisions](README.md)

**Status:** Accepted

## Context

A warning only helps people who can read it. In one shard live people who read Urdu, Sindhi, Pashto or English, and an alert had one title and one message. Sending one alert per language is no way out: every device would get all of them, and a later update or cancellation would have to be repeated for each.

## Decision

- **One alert carries all its texts.** `translations` maps a language tag (BCP 47, such as `ur` or `pt-BR`) to a title and a message, and `language` says what the main text is in. It is one alert with one id, so updating, cancelling, expiring and acknowledging work as before.
- **The operator writes the translations.** PulseGrid does not translate: a wrong word in a warning can hurt people.
- **A device names its language when it connects**, with `lang` in the WebSocket URL. Nothing is stored about it, so no table, token or ticket changes, and a new choice takes effect at the next connection.
- **The worker chooses the text**, live and in replay, by the same function: the tag itself, then shorter forms of it (`ur-pk`, `ur`), then any variant of the same language, then the main text. The device gets only that text, with `language` saying what it is in.
- **Nobody goes without.** A `lang` that is not a valid tag is ignored rather than refused, and a language without a translation gets the main text.
- **A device that names no language gets the alert as published**, with every translation, and can choose itself.
- **New text needs new translations.** `PATCH` with a new title or message is refused (`400`) if the alert has translations and the request gives none; otherwise devices in other languages would keep showing the old instructions. `"translations": {}` removes them on purpose. The check is part of the `UPDATE`, so two changes at once cannot get past it.

## Consequences

- An alert with translations is serialized once per text it has, at most 21 times per shard, whatever the number of devices or the languages they ask for. An alert without translations is sent as before, as the published bytes.
- An alert grows with its translations. At most 20 are allowed, which keeps even the largest alert well below the 1 MB that NATS accepts.
- The reason given with a cancellation is not translated. Devices should show their own words for "cancelled" and may add the reason.
- During a rolling upgrade, a worker of the earlier version sends the whole alert, or in a replay just the main text. A coordinator of the earlier version drops the translations from an update it sends: upgrade the coordinators before using translations.

## Alternatives

- **Storing the language with the device**: survives reconnects, but the device knows its language anyway and connects with it each time; it would add a column, an endpoint and one more value to carry through Redis.
- **Always sending every text**: simplest for the worker, but every device pays for texts it never shows, on what may be a weak mobile connection.
- **Machine translation**: fast and always complete, but nobody checks what it says before thousands of people act on it. A client of the API can still fill in `translations` that way.
