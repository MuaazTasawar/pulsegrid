# 0019. Areas of several shapes, and across longitude 180

[← All decisions](README.md)

**Status:** Accepted. Extends [0016](0016-polygon-alert-areas.md).

## Context

A polygon alert was one shape that could not cross longitude 180. A tsunami warning for a group of islands, or a flood in two valleys, had to be sent as several alerts, each with its own id to update and cancel. Fiji, eastern Russia and the Aleutian Islands lie on both sides of the line, so a warning there had to be cut in two at a place that means nothing to the people warned.

## Decision

- **An area is one or more polygons**: at most 20, with 100 corners each and 500 together. A point is in the area when it is in any of them, so shapes that overlap add up rather than leaving a hole.
- **An edge takes the shorter way round.** One from longitude 179 to -179 crosses the line. Nothing else is needed to draw across it, and no edge within the size limit could mean the longer way.
- **A shape across the line is kept twice**, 360 degrees apart. One copy holds the points west of the line, the other those east of it. The tests for points and cells, in the workers and in Postgres, run on both and need no special case.
- **The whole area must fit within 500 km of its centre**, as one polygon had to. Routing still starts from one circle, and that circle is what earlier versions deliver to.
- **A new field, `polygons`.** It is used for areas of several shapes and those across the line; an ordinary single polygon stays in `polygon`. A worker of the earlier version cannot read a list of lists in `polygon`, nor a shape across the line, and would lose the alert. It ignores a field it does not know and delivers to the circle. The database has a new column for the same reason.

## Consequences

- One alert, one id: updates, cancellations and delivery reports cover the whole area.
- During a rolling upgrade, workers and coordinators of the earlier version treat such an alert as the circle around it. For shapes that lie far apart that circle is much larger than the area, so upgrade everything before using them.
- Clients that draw the area must read `polygons` as well as `polygon`.
- Shapes further apart than the size limit still need separate alerts, as do areas with holes or around a pole.

## Alternatives

- **Several alerts tied together by a group id**: no change to the geometry, but every operation on alerts would need a version for groups, and a device in two shapes would be warned twice.
- **Longitudes beyond 180 in the API** (such as 181): simple for the server, but other systems do not write positions that way, and every client would have to undo it.
- **GeoJSON input** (`MultiPolygon`): a known format, but it puts longitude first, the opposite of the rest of this API, and requires shapes to be cut at the line.
