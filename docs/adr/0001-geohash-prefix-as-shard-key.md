# 0001. A 4-character geohash prefix is the shard key

[← All decisions](README.md)

**Status:** Accepted

## Context

An alert targets a circle on the map. Broadcasting it to every connected device and letting each one check its distance does not scale with the number of devices, and it sends people alerts about places they are not in. The system needs a way to turn a circle into "the workers and sockets that might care" that is cheap, deterministic and the same in every process.

## Decision

- Devices are grouped into **shards named by the 4-character geohash prefix** of their position. A cell is about 39 km × 19.5 km at the equator.
- The coordinator turns an alert circle into shards by expanding rings of neighbouring cells from the center cell, then keeping only the cells whose **nearest point** lies within the radius ([Routing](../routing.md)). It never misses a cell the circle touches and never targets one it does not.
- The worker that holds a targeted shard checks **every socket against the exact circle** before sending, so precision does not depend on the cell size.

## Consequences

- No lookup table: any process can compute a device's shard and an alert's shards from coordinates alone, and neighbours are computable.
- Shards map one to one onto NATS subjects ([0002](0002-nats-subject-per-shard-with-jetstream-replay.md)).
- Cells are rectangles whose width depends on latitude, and the number of cells a large circle reaches grows sharply near the poles. Ring expansion is capped at 100 rings; a request that would need more is rejected instead of silently covering too little.
- A dense city makes a hot shard; one worker must hold all its sockets. Splitting a shard would need a longer prefix for that area, which the system does not do.
- A shard the circle only clips still receives the alert, and its worker pays one distance check per socket to filter it.

## Alternatives

- **A spatial index per request** (PostGIS query for the devices inside the circle, then a message per device): exact, but the coordinator's work and message count grow with the audience.
- **A finer prefix** (5 characters, about 4.9 km × 4.9 km): more precise routing, but many more shards and subjects, and a city-sized alert touches dozens of them.
- **A coarser prefix** (3 characters): one worker could end up owning a whole region.
