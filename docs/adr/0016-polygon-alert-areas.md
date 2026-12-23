# 0016. Polygon alert areas

[← All decisions](README.md)

**Status:** Accepted; extended by [0019](0019-areas-of-several-shapes-and-longitude-180.md), which allows several polygons and crossing the antimeridian

## Context

Alerts covered a circle. Real warning areas rarely are: a flood follows a river, a wildfire evacuation follows roads and ridges, a storm warning follows district borders. A circle large enough to cover such an area also reaches many people it does not concern, which teaches them to ignore alerts. Operators need to draw the area.

## Decision

- **An alert's area is a circle or a simple polygon**: 3 to 100 corners, no crossing edges, no holes, within ±85° latitude, not across the antimeridian, and within 500 km of its centre.
- **Edges are straight on a Web Mercator map.** The geometry works on longitude and Mercator y. That is what the dashboard's map and most web maps draw, so the delivered area matches the drawn one. Edges straight in latitude and longitude would be simpler to state, but a long diagonal edge would then lie kilometres away from the line on the map.
- **Routing goes through a circle around the polygon.** The existing, tested circle routing finds candidate cells, and a polygon-cell test keeps those the polygon reaches. There is no second routing algorithm to get wrong.
- **The alert keeps `center` and `radius_meters`**, as that circle, and adds `polygon`. Workers, replays and clients of an earlier version still read the alert and treat it as the circle. The database keeps its columns and adds one.
- **The same point-in-polygon test runs in three places**: the worker, the replay and Postgres. Postgres gets the polygon's edges already converted, as arrays, so its test uses the same numbers as the Rust one.

## Consequences

- During a rolling upgrade, a worker of the earlier version delivers a polygon alert to its whole circle: some devices outside the polygon may get it, none inside miss it.
- Areas that cross the antimeridian, contain a pole or have holes must be sent as several alerts.
- Postgres tests each candidate device against every edge, so counting is slower for polygons with many corners. The polygon's bounds filter the rows first, and alerts are rare next to deliveries.
- An alert's area cannot be changed by `PATCH`, as before: moving an alert means cancelling it and sending a new one.

## Alternatives

- **PostGIS**: exact geodesic polygons and spatial indexes in the database, but the workers would still need their own test, the image and the managed-database choices would grow, and the two tests could disagree.
- **Great-circle edges**: correct on the globe, but they do not match what a web map draws, and the containment test is more complex.
- **A list of geohash cells as the area**: trivial to route, but coarse (cells are 150 m to 40 km), and nothing an operator can draw directly.
