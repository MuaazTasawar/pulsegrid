# Core Algorithm: Geohash Shard Routing

[← Back to the README](../README.md) · [All docs](README.md)

How an alert circle becomes a set of shards, and what that does and does not guarantee.

- [Two precisions, two purposes](#two-precisions-two-purposes)
- [Algorithm](#algorithm)
- [Visualizing the grid](#visualizing-the-grid)
- [Complexity](#complexity)
- [What this does and does not guarantee](#what-this-does-and-does-not-guarantee)

Implemented in [`crates/domain/src/geo.rs`](../crates/domain/src/geo.rs). This is the heart of the project.

## Two precisions, two purposes

| Constant | Value | Approx. cell size | Purpose |
|---|---|---|---|
| `GEOHASH_PRECISION` | 7 chars | ~153 m × 153 m | Fine-grained device location identity (stored in `devices.geohash`) |
| `SHARD_PREFIX_LENGTH` | 4 chars | ~39 km × 19.5 km | Coarse **shard key**: decides which worker owns a device |

A device's shard prefix is simply the first 4 characters of its 7-character geohash. For example, the cell `tkrt` spans latitude 24.785 to 24.961 and longitude 66.797 to 67.148, which contains central Karachi.

## Algorithm

Given `center` and `radius_meters` (valid range `(0, 500000]`):

1. **Encode** the center to its 4-char geohash cell.
2. **Compute how many rings of cells the circle can reach.** The circle's angular extent is `radius / Earth radius` in latitude and `asin(sin(extent) / cos(latitude))` in longitude (wider at high latitude; the whole globe if the circle reaches a pole). Measured in whole cells, `rings = max(floor(lat_extent / cell_height) + 1, floor(lon_extent / cell_width) + 1, 1)`. If `rings` exceeds `MAX_RING_EXPANSION` (100, only possible very near the poles) the request is rejected rather than silently under-covering the circle.
3. **BFS ring expansion**: starting from the center cell, repeat `rings` times: for every cell in the current frontier, add its 8 neighbors (N, NE, E, SE, S, SW, W, NW) that have not been visited. Newly discovered cells become the next frontier.
4. **Exact prune**: grid expansion over-covers (cells are rectangles, alerts are circles). Keep a cell only if the great-circle distance from the alert center to the **nearest point of the cell** is `<= radius` (plus a 1 m margin for floating-point error). The nearest point is worked out on the sphere, not on a flat map: when the center's longitude falls inside the cell it lies on the nearest parallel, otherwise on the nearer meridian at the foot of the perpendicular (`distance_to_bounds_meters` in `geo.rs`).
5. **Return** the surviving prefixes. The coordinator publishes once to `alerts.geo.<prefix>` for each.

```mermaid
flowchart TD
    A["Alert center + radius"] --> B["Validate: 0 < radius <= 500 km"]
    B --> C["Encode center to its 4-char geohash cell"]
    C --> D["Angular extent of the circle in latitude and longitude"]
    D --> E["rings = max of whole cells reached in lat and lon, at least 1"]
    E --> F{"rings > 100?"}
    F -- yes --> X["Reject: radius too large for this latitude"]
    F -- no --> G["frontier = center cell, visited = center cell"]
    G --> H{"ring < rings?"}
    H -- yes --> I["For each cell in frontier add its unvisited neighbors to next_frontier"]
    I --> J{"next_frontier empty?"}
    J -- yes --> K
    J -- no --> L["frontier = next_frontier"]
    L --> H
    H -- no --> K["Exact prune: keep a cell if dist(center, nearest point of cell) <= radius"]
    K --> M["Target shard prefixes"]
    M --> N["Publish alerts.geo.PREFIX per prefix"]
```

## Visualizing the grid

A 5 km alert is far smaller than one 39 km × 19.5 km cell, so `rings = 1` and the BFS yields the 3×3 neighborhood (9 cells). The prune then keeps only the cells the circle really reaches. Two centers show the difference:

```
        before prune (9 cells)       (24.8607, 67.0011)        (24.7852, 67.0011)
                                     central Karachi           benchmark default

      +-----+-----+-----+         +-----+-----+-----+       +-----+-----+-----+
      | nw  |  n  | ne  |         |     |     |     |       |     |     |     |
      +-----+-----+-----+         +-----+-----+-----+       +-----+-----+-----+
      |  w  |  C  |  e  |  --->   |     | tkrt|     |       |     | tkrt|     |
      +-----+-----+-----+         +-----+-----+-----+       +-----+-----+-----+
      | sw  |  s  | se  |         |     |     |     |       |     | tkrs|     |
      +-----+-----+-----+         +-----+-----+-----+       +-----+-----+-----+
                      C = cell containing the alert center (tkrt)
```

- **Central Karachi (24.8607, 67.0011):** the nearest edge of `tkrt` is its southern one, about 8.4 km away, so the whole 5 km circle lies inside one cell and only `tkrt` is targeted.
- **Benchmark default (24.7852, 67.0011):** the center sits about 5 m north of the border between `tkrt` and `tkrs`, so the circle crosses it and both shards are targeted. This is deliberate: `scripts/bench.ps1` puts one worker on each side of that border.

The unit tests in `geo.rs` check both directions over a grid of centers and radii: every point inside a circle lands in a targeted shard, and every targeted shard really touches the circle.

## Polygons

An alert can cover a polygon instead of a circle (see [`POST /alerts`](api.md#post-alerts)). It reuses the circle routing rather than adding a second algorithm:

1. **A circle around the polygon.** Its centre is the middle of the polygon's bounds on the map. Its radius is the farthest of 16 points along each edge, plus 1% and 10 m. This circle is stored as the alert's `center` and `radius_meters`.
2. **The circle's cells, filtered.** Routing takes the cells that circle reaches, as above, and keeps those the polygon reaches: a corner of the polygon lies in the cell, a corner of the cell lies in the polygon, or an edge crosses a side of the cell. A cell is widened by 10⁻⁹ degrees for the test, so floating point error cannot drop one the polygon only touches.
3. **Delivery to the polygon itself.** The worker tests each socket's position with ray casting, and so does the replay. Postgres runs the same test, on the same numbers, to count and list the devices inside.

**Edges are straight on a Web Mercator map**, not in latitude and longitude. All of the geometry works on longitude and Mercator y, where such edges are straight. That is what the dashboard's map, and most web maps, draw, so the shape an operator draws is the area that gets the alert. With edges straight in latitude, a 500 km diagonal edge would sit several kilometres away from the drawn line.

**Several polygons** make one area: a device or a cell is in it when it is in any of them. The circle of step 1 is then drawn around all of them.

**Across longitude 180**, an edge takes the shorter way round. Such a polygon is kept as two copies, 360° apart, one for the points on each side of the line, and every test runs on both. A property test checks that an area on the line holds exactly the points it would hold at longitude 0.

**Limits:** 3 to 100 corners per polygon, 20 polygons and 500 corners per area, no crossing edges, no holes, latitudes within ±85° (Web Mercator ends at about 85.05°), not around a pole, and the whole area within 500 km of its centre. Anything beyond that can be sent as several alerts.

**Older workers.** A worker from before polygons ignores the `polygon` field, and one from before several polygons ignores `polygons`; it delivers to the whole circle. During a rolling upgrade, a polygon alert can therefore reach a few devices outside its polygon until every worker is upgraded. It never misses one inside.

## Complexity

Routing cost depends on **rings**, which depends on **radius / cell size**, not on the number of devices. Rings are bounded at 100, so at most `(2·100+1)² = 40,401` candidate cells in the worst case near the poles. In practice it is a handful.

## What this does and does not guarantee

- ✅ **Coverage**: a cell is kept whenever its nearest point is within the radius, so a device inside the circle always lands in a targeted shard. The unit tests check this for points sampled inside circles at many centers and radii, the integration tests assert that a device's own shard is among its alert's targets, and `db_lifecycle_test` checks that the SQL circle queries agree with the Rust geometry.
- ✅ **Circle-accurate delivery**: routing only decides which workers get the message. Each worker then delivers only to sockets whose position is inside the circle (`filtered_out` in the telemetry counts the others). The end-to-end test sends an alert to a device 0 m from the center and checks that a device 6.7 km away, in the same shard, gets nothing.
- ✅ **No needless shards**: every targeted shard really touches the circle (to within the 1 m margin), so an alert is never published to a neighbor it does not reach.
- ⚠️ **A shard is all or nothing.** A targeted shard receives the alert even if none of its devices are inside the circle; the worker's per-device filter then delivers to nobody there.
