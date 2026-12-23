//! Alert areas drawn as polygons.
//!
//! A polygon's edges are straight lines on a Web Mercator map, the
//! projection of the dashboard's map and of most web maps. So the area an
//! operator draws there is exactly the area whose devices get the alert.
//! All the geometry here works on (longitude, Mercator y) points, where
//! such edges are straight.
//!
//! A polygon is kept simple on purpose: 3 to [`MAX_VERTICES`] corners, no
//! crossing edges, no holes, latitudes within [`MAX_LATITUDE`]. An area may
//! have several of them ([`Polygons`]); a point is in the area when it is in
//! any. The whole area must fit inside a circle the circle routing accepts,
//! which is what routing starts from.
//!
//! An edge takes the shorter way round, so one from longitude 179 to -179
//! crosses the antimeridian (longitude 180). The shape is then worked on
//! twice, 360 degrees apart: one copy holds the points west of the line, the
//! other those east of it, and no test has to think about the line.

use std::f64::consts::FRAC_PI_4;

use serde::{Deserialize, Serialize};

use crate::device::Location;
use crate::errors::AppError;
use crate::geo::{self, BoundingBox, MAX_RADIUS_METERS};

/// The most corners a polygon may have.
pub const MAX_VERTICES: usize = 100;
/// The highest latitude, north or south, a corner may have. Web Mercator
/// ends at about 85.05 degrees.
pub const MAX_LATITUDE: f64 = 85.0;
/// The most polygons one area may have.
pub const MAX_PARTS: usize = 20;
/// The most corners all polygons of an area may have together.
pub const MAX_TOTAL_VERTICES: usize = 500;
/// Points taken along each edge when working out the enclosing circle.
const SAMPLES_PER_EDGE: usize = 16;
/// Slack added to a cell before testing it against a polygon, in degrees,
/// so that floating point error can never drop a cell the polygon touches.
const CELL_SLACK_DEG: f64 = 1e-9;

/// A point on the Web Mercator plane: longitude in degrees, and Mercator y.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Point {
    x: f64,
    y: f64,
}

/// Mercator y of a latitude in degrees.
pub fn mercator_y(lat: f64) -> f64 {
    (FRAC_PI_4 + lat.to_radians() / 2.0).tan().ln()
}

/// The latitude in degrees of a Mercator y.
fn latitude_of(y: f64) -> f64 {
    (2.0 * y.exp().atan() - 2.0 * FRAC_PI_4).to_degrees()
}

fn point_of(location: &Location) -> Point {
    Point {
        x: location.lon,
        y: mercator_y(location.lat),
    }
}

/// A checked alert polygon. Serialized as `[[lat, lon], ...]`, without the
/// first corner repeated at the end.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "Vec<[f64; 2]>", into = "Vec<[f64; 2]>")]
pub struct Polygon {
    vertices: Vec<Location>,
    /// The shape on the map. For one across the antimeridian its longitudes
    /// run past 180, and a second copy lies 360 degrees further west.
    rings: Vec<Ring>,
}

/// One closed line on the map.
#[derive(Debug, Clone)]
struct Ring {
    points: Vec<Point>,
    bounds: BoundingBox,
}

impl PartialEq for Polygon {
    fn eq(&self, other: &Self) -> bool {
        self.vertices == other.vertices
    }
}

impl TryFrom<Vec<[f64; 2]>> for Polygon {
    type Error = AppError;

    fn try_from(corners: Vec<[f64; 2]>) -> Result<Self, AppError> {
        if corners.len() > MAX_VERTICES + 1 {
            return Err(too_many());
        }
        let vertices = corners
            .into_iter()
            .map(|[lat, lon]| Location::new(lat, lon))
            .collect::<Result<Vec<_>, _>>()?;
        Polygon::new(vertices)
    }
}

impl From<Polygon> for Vec<[f64; 2]> {
    fn from(polygon: Polygon) -> Self {
        polygon.vertices.iter().map(|v| [v.lat, v.lon]).collect()
    }
}

fn invalid(why: &str) -> AppError {
    AppError::Validation(format!("invalid polygon: {why}"))
}

fn too_many() -> AppError {
    invalid(&format!("it may have at most {MAX_VERTICES} corners"))
}

impl Polygon {
    /// Checks the corners and makes the polygon. A last corner equal to the
    /// first closes the ring and is dropped.
    pub fn new(mut vertices: Vec<Location>) -> Result<Self, AppError> {
        if vertices.len() > 3 && vertices.first() == vertices.last() {
            vertices.pop();
        }
        if vertices.len() < 3 {
            return Err(invalid("it needs at least 3 corners"));
        }
        if vertices.len() > MAX_VERTICES {
            return Err(too_many());
        }
        if vertices.iter().any(|v| v.lat.abs() > MAX_LATITUDE) {
            return Err(invalid(&format!(
                "corners must lie between latitudes -{MAX_LATITUDE} and {MAX_LATITUDE}"
            )));
        }

        let points = unwrapped(&vertices)?;
        let n = points.len();
        if (0..n).any(|i| points[i] == points[(i + 1) % n]) {
            return Err(invalid("two corners in a row are the same"));
        }

        let lats = vertices.iter().map(|v| v.lat);
        let lons = points.iter().map(|p| p.x);
        let bounds = BoundingBox {
            min_lat: lats.clone().fold(f64::INFINITY, f64::min),
            max_lat: lats.fold(f64::NEG_INFINITY, f64::max),
            min_lon: lons.clone().fold(f64::INFINITY, f64::min),
            max_lon: lons.fold(f64::NEG_INFINITY, f64::max),
        };

        let twice_area: f64 = (0..n)
            .map(|i| {
                let (a, b) = (points[i], points[(i + 1) % n]);
                a.x * b.y - b.x * a.y
            })
            .sum();
        if twice_area.abs() < 1e-12 {
            return Err(invalid("it has no area"));
        }
        if !is_simple(&points) {
            return Err(invalid("its edges cross or overlap"));
        }

        let mut rings = vec![Ring { points, bounds }];
        if bounds.max_lon > 180.0 {
            rings.push(rings[0].shifted(-360.0));
        }
        let polygon = Self { vertices, rings };
        check_size(std::slice::from_ref(&polygon))?;
        Ok(polygon)
    }

    /// The corners, in the order given.
    pub fn vertices(&self) -> &[Location] {
        &self.vertices
    }

    /// Whether a version that knew one polygon per alert, and none across
    /// the antimeridian, accepts this one.
    pub fn is_plain(&self) -> bool {
        let lons = self.vertices.iter().map(|v| v.lon);
        let west = lons.clone().fold(f64::INFINITY, f64::min);
        lons.fold(f64::NEG_INFINITY, f64::max) - west <= 180.0
    }

    /// Whether a point lies inside the polygon (ray casting). A point
    /// exactly on an edge may count either way. The database runs the same
    /// test with the numbers from [`edges`].
    pub fn contains(&self, location: &Location) -> bool {
        self.rings.iter().any(|ring| ring.contains(location))
    }

    /// Whether the polygon reaches into a latitude/longitude rectangle,
    /// such as a shard's cell. Touching its border counts.
    pub fn intersects(&self, cell: &BoundingBox) -> bool {
        self.rings.iter().any(|ring| ring.intersects(cell))
    }

    /// Reads `lat,lon;lat,lon;...`, the form used in query strings.
    pub fn parse(text: &str) -> Result<Self, AppError> {
        let corners = text
            .split(';')
            .filter(|c| !c.trim().is_empty())
            .take(MAX_VERTICES + 2)
            .map(|corner| {
                let (lat, lon) = corner.split_once(',').ok_or_else(|| {
                    invalid("write each corner as lat,lon and separate them with ;")
                })?;
                let number = |s: &str| {
                    s.trim()
                        .parse::<f64>()
                        .map_err(|_| invalid(&format!("'{}' is not a number", s.trim())))
                };
                Ok([number(lat)?, number(lon)?])
            })
            .collect::<Result<Vec<_>, AppError>>()?;
        Polygon::try_from(corners)
    }
}

impl Ring {
    /// The same line, `degrees` further east.
    fn shifted(&self, degrees: f64) -> Self {
        let mut ring = self.clone();
        for p in &mut ring.points {
            p.x += degrees;
        }
        ring.bounds.min_lon += degrees;
        ring.bounds.max_lon += degrees;
        ring
    }

    fn contains(&self, location: &Location) -> bool {
        if !self.bounds.contains(location.lat, location.lon) {
            return false;
        }
        let p = point_of(location);
        let n = self.points.len();
        let mut inside = false;
        for i in 0..n {
            let (a, b) = (self.points[i], self.points[(i + 1) % n]);
            if crosses(a, b, p) {
                inside = !inside;
            }
        }
        inside
    }

    fn intersects(&self, cell: &BoundingBox) -> bool {
        let b = self.bounds;
        if cell.max_lat + CELL_SLACK_DEG < b.min_lat
            || cell.min_lat - CELL_SLACK_DEG > b.max_lat
            || cell.max_lon + CELL_SLACK_DEG < b.min_lon
            || cell.min_lon - CELL_SLACK_DEG > b.max_lon
        {
            return false;
        }
        let (x0, x1) = (cell.min_lon - CELL_SLACK_DEG, cell.max_lon + CELL_SLACK_DEG);
        let (y0, y1) = (
            mercator_y((cell.min_lat - CELL_SLACK_DEG).max(-90.0)),
            mercator_y((cell.max_lat + CELL_SLACK_DEG).min(90.0)),
        );
        // A corner of the polygon in the cell.
        if self
            .points
            .iter()
            .any(|p| p.x >= x0 && p.x <= x1 && p.y >= y0 && p.y <= y1)
        {
            return true;
        }
        let corners = [
            Point { x: x0, y: y0 },
            Point { x: x1, y: y0 },
            Point { x: x1, y: y1 },
            Point { x: x0, y: y1 },
        ];
        // The cell inside the polygon.
        let n = self.points.len();
        let inside = |p: Point| {
            (0..n)
                .filter(|&i| crosses(self.points[i], self.points[(i + 1) % n], p))
                .count()
                % 2
                == 1
        };
        if inside(corners[0]) {
            return true;
        }
        // Otherwise only an edge crossing a side of the cell can join them.
        (0..n).any(|i| {
            let (a, b) = (self.points[i], self.points[(i + 1) % n]);
            (0..4).any(|k| segments_meet(a, b, corners[k], corners[(k + 1) % 4]))
        })
    }
}

/// The corners on the map, following each edge the shorter way round: where
/// one crosses the antimeridian, the longitudes carry on past 180 (or -180).
/// The whole is then placed so that its west end is within -180 and 180.
fn unwrapped(vertices: &[Location]) -> Result<Vec<Point>, AppError> {
    let mut turns = 0.0;
    let mut turn_at = |from: &Location, to: &Location| {
        if to.lon - from.lon > 180.0 {
            turns -= 1.0;
        } else if to.lon - from.lon < -180.0 {
            turns += 1.0;
        }
        turns
    };
    let mut points = vec![point_of(&vertices[0])];
    for pair in vertices.windows(2) {
        let mut p = point_of(&pair[1]);
        p.x += 360.0 * turn_at(&pair[0], &pair[1]);
        points.push(p);
    }
    if turn_at(&vertices[vertices.len() - 1], &vertices[0]) != 0.0 {
        return Err(invalid("it may not go around a pole"));
    }
    let west = points.iter().map(|p| p.x).fold(f64::INFINITY, f64::min);
    let shift = -360.0 * ((west + 180.0) / 360.0).floor();
    for p in &mut points {
        p.x += shift;
    }
    Ok(points)
}

/// One or more polygons that together are an alert's area. They may touch or
/// overlap. Serialized as a list of polygons.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Vec<Vec<[f64; 2]>>", into = "Vec<Vec<[f64; 2]>>")]
pub struct Polygons(Vec<Polygon>);

impl Polygons {
    pub fn new(parts: Vec<Polygon>) -> Result<Self, AppError> {
        if parts.is_empty() {
            return Err(invalid("there must be at least one"));
        }
        if parts.len() > MAX_PARTS {
            return Err(too_many_parts());
        }
        if parts.iter().map(|p| p.vertices.len()).sum::<usize>() > MAX_TOTAL_VERTICES {
            return Err(invalid(&format!(
                "all parts together may have at most {MAX_TOTAL_VERTICES} corners"
            )));
        }
        check_size(&parts)?;
        Ok(Self(parts))
    }

    /// Reads polygons as [`Polygon::parse`] does, with `|` between them.
    pub fn parse(text: &str) -> Result<Self, AppError> {
        let parts = text
            .split('|')
            .take(MAX_PARTS + 1)
            .map(Polygon::parse)
            .collect::<Result<Vec<_>, _>>()?;
        Self::new(parts)
    }

    pub fn into_parts(self) -> Vec<Polygon> {
        self.0
    }
}

fn too_many_parts() -> AppError {
    invalid(&format!("an area may have at most {MAX_PARTS} parts"))
}

impl std::ops::Deref for Polygons {
    type Target = [Polygon];

    fn deref(&self) -> &[Polygon] {
        &self.0
    }
}

impl From<Polygon> for Polygons {
    fn from(polygon: Polygon) -> Self {
        Self(vec![polygon])
    }
}

impl TryFrom<Vec<Vec<[f64; 2]>>> for Polygons {
    type Error = AppError;

    fn try_from(parts: Vec<Vec<[f64; 2]>>) -> Result<Self, AppError> {
        if parts.len() > MAX_PARTS {
            return Err(too_many_parts());
        }
        Self::new(
            parts
                .into_iter()
                .map(Polygon::try_from)
                .collect::<Result<_, _>>()?,
        )
    }
}

impl From<Polygons> for Vec<Vec<[f64; 2]>> {
    fn from(polygons: Polygons) -> Self {
        polygons.0.into_iter().map(Into::into).collect()
    }
}

/// Whether a point lies in any of the polygons.
pub fn contains(parts: &[Polygon], location: &Location) -> bool {
    parts.iter().any(|p| p.contains(location))
}

/// The smallest latitude/longitude rectangle around the polygons. It spans
/// all longitudes if one of them crosses the antimeridian.
pub fn bounds(parts: &[Polygon]) -> BoundingBox {
    around(parts.iter().flat_map(|p| &p.rings).map(|r| r.bounds))
}

fn around(boxes: impl Iterator<Item = BoundingBox>) -> BoundingBox {
    let none = BoundingBox {
        min_lat: f64::INFINITY,
        max_lat: f64::NEG_INFINITY,
        min_lon: f64::INFINITY,
        max_lon: f64::NEG_INFINITY,
    };
    boxes.fold(none, |a, b| BoundingBox {
        min_lat: a.min_lat.min(b.min_lat),
        max_lat: a.max_lat.max(b.max_lat),
        min_lon: a.min_lon.min(b.min_lon),
        max_lon: a.max_lon.max(b.max_lon),
    })
}

/// The edges as columns: Mercator y and longitude of each edge's start, then
/// of its end; and for each edge the number of the ring it belongs to. A
/// point is inside when it is inside any ring. What the database's polygon
/// test is given.
pub fn edges(parts: &[Polygon]) -> ([Vec<f64>; 4], Vec<i32>) {
    let mut out: [Vec<f64>; 4] = Default::default();
    let mut rings = Vec::new();
    for (number, ring) in parts.iter().flat_map(|p| &p.rings).enumerate() {
        let n = ring.points.len();
        for i in 0..n {
            let (a, b) = (ring.points[i], ring.points[(i + 1) % n]);
            out[0].push(a.y);
            out[1].push(a.x);
            out[2].push(b.y);
            out[3].push(b.x);
            rings.push(number as i32);
        }
    }
    (out, rings)
}

/// A circle that contains all the polygons: the centre of their bounds on
/// the map, and a little more than the farthest point of their edges.
/// Routing and database queries start from it, then keep only what is inside
/// a polygon.
pub fn enclosing_circle(parts: &[Polygon]) -> (Location, f64) {
    // Each part where it is nearest to the first, which matters when they
    // lie on both sides of the antimeridian.
    let middle = |r: &Ring| (r.bounds.min_lon + r.bounds.max_lon) / 2.0;
    let first = middle(&parts[0].rings[0]);
    let rings: Vec<Ring> = parts
        .iter()
        .map(|p| &p.rings[0])
        .map(|r| r.shifted(360.0 * ((first - middle(r)) / 360.0).round()))
        .collect();
    let b = around(rings.iter().map(|r| r.bounds));
    let y = (mercator_y(b.min_lat) + mercator_y(b.max_lat)) / 2.0;
    let mut lon = (b.min_lon + b.max_lon) / 2.0;
    if lon > 180.0 {
        lon -= 360.0;
    } else if lon < -180.0 {
        lon += 360.0;
    }
    let center = Location {
        lat: latitude_of(y),
        lon,
    };
    let mut farthest: f64 = 0.0;
    for points in rings.iter().map(|r| &r.points) {
        for (i, a) in points.iter().enumerate() {
            let c = points[(i + 1) % points.len()];
            for s in 0..SAMPLES_PER_EDGE {
                let t = s as f64 / SAMPLES_PER_EDGE as f64;
                let lat = latitude_of(a.y + (c.y - a.y) * t);
                let lon = a.x + (c.x - a.x) * t;
                farthest = farthest.max(geo::haversine_distance_meters(
                    center.lat, center.lon, lat, lon,
                ));
            }
        }
    }
    (center, farthest * 1.01 + 10.0)
}

fn check_size(parts: &[Polygon]) -> Result<(), AppError> {
    if enclosing_circle(parts).1 > MAX_RADIUS_METERS {
        return Err(invalid(&format!(
            "it is too large: the whole area must fit within {} km of its centre",
            MAX_RADIUS_METERS / 1000.0
        )));
    }
    Ok(())
}

/// Every shard prefix whose cell one of the polygons reaches: the cells of
/// their enclosing circle, kept when a polygon reaches them. Sorted.
pub fn shard_prefixes(parts: &[Polygon]) -> Result<Vec<String>, AppError> {
    let (center, radius) = enclosing_circle(parts);
    let mut kept = Vec::new();
    for prefix in geo::shard_prefixes_for_radius(&center, radius)? {
        let cell = geo::cell_bounds(&prefix)?;
        if parts.iter().any(|p| p.intersects(&cell)) {
            kept.push(prefix);
        }
    }
    Ok(kept)
}

/// Whether the edge a-b crosses the ray going east from p. The half-open
/// test on y counts a corner exactly at p's height once.
fn crosses(a: Point, b: Point, p: Point) -> bool {
    (a.y > p.y) != (b.y > p.y) && p.x < (b.x - a.x) * (p.y - a.y) / (b.y - a.y) + a.x
}

fn orientation(a: Point, b: Point, c: Point) -> f64 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

fn within(a: Point, b: Point, p: Point) -> bool {
    p.x >= a.x.min(b.x) && p.x <= a.x.max(b.x) && p.y >= a.y.min(b.y) && p.y <= a.y.max(b.y)
}

/// Whether two segments share at least one point.
fn segments_meet(a: Point, b: Point, c: Point, d: Point) -> bool {
    let (d1, d2) = (orientation(c, d, a), orientation(c, d, b));
    let (d3, d4) = (orientation(a, b, c), orientation(a, b, d));
    if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0))
        && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0))
    {
        return true;
    }
    (d1 == 0.0 && within(c, d, a))
        || (d2 == 0.0 && within(c, d, b))
        || (d3 == 0.0 && within(a, b, c))
        || (d4 == 0.0 && within(a, b, d))
}

/// No two edges meet, except neighbours at their shared corner, and
/// neighbours do not fold back over each other.
fn is_simple(points: &[Point]) -> bool {
    let n = points.len();
    let edge = |i: usize| (points[i], points[(i + 1) % n]);
    for i in 0..n {
        let (a, b) = edge(i);
        let c = points[(i + 2) % n];
        // b is shared with the next edge, b-c: folding back means the two
        // edges lie on one line and point the same way from b.
        if orientation(a, b, c) == 0.0
            && (a.x - b.x) * (c.x - b.x) + (a.y - b.y) * (c.y - b.y) > 0.0
        {
            return false;
        }
        for j in i + 2..n {
            if i == 0 && j == n - 1 {
                continue; // the last edge is the first one's other neighbour
            }
            let (c, d) = edge(j);
            if segments_meet(a, b, c, d) {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(lat: f64, lon: f64) -> Location {
        Location::new(lat, lon).unwrap()
    }

    /// A square of about 11 km around Karachi's centre.
    fn square() -> Polygon {
        Polygon::new(vec![
            loc(24.81, 66.95),
            loc(24.81, 67.05),
            loc(24.91, 67.05),
            loc(24.91, 66.95),
        ])
        .unwrap()
    }

    #[test]
    fn contains_points_inside_and_not_outside() {
        let p = square();
        assert!(p.contains(&loc(24.86, 67.0)));
        assert!(!p.contains(&loc(24.95, 67.0)));
        assert!(!p.contains(&loc(24.86, 67.1)));
    }

    #[test]
    fn a_concave_polygon_leaves_out_its_notch() {
        // A U shape: the notch in the middle is outside.
        let u = Polygon::new(vec![
            loc(0.0, 0.0),
            loc(0.0, 3.0),
            loc(3.0, 3.0),
            loc(3.0, 2.0),
            loc(1.0, 2.0),
            loc(1.0, 1.0),
            loc(3.0, 1.0),
            loc(3.0, 0.0),
        ])
        .unwrap();
        assert!(u.contains(&loc(2.0, 0.5)));
        assert!(u.contains(&loc(2.0, 2.5)));
        assert!(!u.contains(&loc(2.0, 1.5)));
        assert!(u.contains(&loc(0.5, 1.5)));
    }

    #[test]
    fn edges_are_straight_on_the_map_not_in_latitude() {
        // An edge from (30, 0) to (34, 4). Halfway in longitude, a straight
        // line on the map is about 2 km north of the midpoint in latitude.
        let p = Polygon::new(vec![loc(30.0, 0.0), loc(34.0, 4.0), loc(30.0, 4.0)]).unwrap();
        let on_map = latitude_of((mercator_y(30.0) + mercator_y(34.0)) / 2.0);
        assert!(on_map > 32.02);
        assert!(p.contains(&loc(on_map - 0.001, 2.0)));
        assert!(!p.contains(&loc(on_map + 0.001, 2.0)));
        assert!(p.contains(&loc(32.01, 2.0)));
    }

    #[test]
    fn a_closing_corner_is_dropped() {
        let mut corners = square().vertices().to_vec();
        corners.push(corners[0]);
        assert_eq!(Polygon::new(corners).unwrap(), square());
    }

    #[test]
    fn bad_polygons_are_refused() {
        let cases: Vec<(Vec<Location>, &str)> = vec![
            (vec![loc(0.0, 0.0), loc(1.0, 1.0)], "at least 3"),
            (vec![loc(0.0, 0.0), loc(1.0, 0.0), loc(2.0, 0.0)], "no area"),
            (
                vec![loc(0.0, 0.0), loc(0.0, 1.0), loc(0.0, 1.0), loc(1.0, 1.0)],
                "same",
            ),
            (
                // A bow tie: two edges cross.
                vec![loc(0.0, 0.0), loc(2.0, 2.0), loc(2.0, 0.0), loc(0.0, 1.0)],
                "cross",
            ),
            (
                vec![loc(80.0, 0.0), loc(80.0, 120.0), loc(80.0, -120.0)],
                "pole",
            ),
            (
                vec![loc(86.0, 0.0), loc(86.0, 1.0), loc(85.0, 1.0)],
                "latitudes",
            ),
            (
                vec![loc(0.0, 0.0), loc(0.0, 10.0), loc(10.0, 10.0)],
                "too large",
            ),
            (
                // A spike: the third edge folds back over the second.
                vec![loc(0.0, 0.0), loc(0.0, 0.2), loc(0.0, 0.1), loc(0.1, 0.1)],
                "cross",
            ),
        ];
        for (corners, expected) in cases {
            let err = Polygon::new(corners.clone()).unwrap_err().to_string();
            assert!(err.contains(expected), "{corners:?}: {err}");
        }
        let many: Vec<[f64; 2]> = (0..=MAX_VERTICES + 1)
            .map(|i| {
                let a = i as f64 / (MAX_VERTICES + 2) as f64 * std::f64::consts::TAU;
                [a.sin() * 0.1, a.cos() * 0.1]
            })
            .collect();
        assert!(Polygon::try_from(many)
            .unwrap_err()
            .to_string()
            .contains("at most"));
    }

    #[test]
    fn the_enclosing_circle_contains_every_edge() {
        let p = Polygon::new(vec![loc(50.0, 0.0), loc(50.0, 4.0), loc(52.0, 2.0)]).unwrap();
        let (center, radius) = enclosing_circle(std::slice::from_ref(&p));
        let points = &p.rings[0].points;
        let n = points.len();
        for i in 0..n {
            let (a, b) = (points[i], points[(i + 1) % n]);
            for s in 0..=1000 {
                let t = s as f64 / 1000.0;
                let q = loc(latitude_of(a.y + (b.y - a.y) * t), a.x + (b.x - a.x) * t);
                assert!(geo::distance_meters(&center, &q) <= radius);
            }
        }
    }

    #[test]
    fn json_is_a_list_of_lat_lon_pairs_and_is_checked() {
        let p = square();
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v[0], serde_json::json!([24.81, 66.95]));
        assert_eq!(v.as_array().unwrap().len(), 4);
        assert_eq!(serde_json::from_value::<Polygon>(v).unwrap(), p);
        let bow_tie = serde_json::json!([[0, 0], [1, 1], [1, 0], [0, 1]]);
        assert!(serde_json::from_value::<Polygon>(bow_tie).is_err());
        assert!(
            serde_json::from_value::<Polygon>(serde_json::json!([[95, 0], [1, 1], [1, 0]]))
                .is_err()
        );
    }

    #[test]
    fn query_form_parses() {
        let p = Polygon::parse("24.81,66.95; 24.81,67.05;24.91,67.05;24.91,66.95").unwrap();
        assert_eq!(p, square());
        assert!(Polygon::parse("24.81,66.95;24.81").is_err());
        assert!(Polygon::parse("a,b;1,1;2,0").is_err());
    }

    #[test]
    fn intersects_cells_it_reaches_and_not_others() {
        let p = square();
        let cell = |a: f64, b: f64, c: f64, d: f64| BoundingBox {
            min_lat: a,
            max_lat: b,
            min_lon: c,
            max_lon: d,
        };
        // The cell holds the polygon.
        assert!(p.intersects(&cell(24.0, 25.0, 66.0, 68.0)));
        // The polygon holds the cell.
        assert!(p.intersects(&cell(24.85, 24.86, 67.0, 67.01)));
        // Overlapping corners.
        assert!(p.intersects(&cell(24.9, 25.0, 67.04, 67.2)));
        // An edge crosses the cell, no corner of either inside the other.
        assert!(p.intersects(&cell(24.85, 24.86, 66.9, 67.1)));
        // Apart.
        assert!(!p.intersects(&cell(25.0, 25.1, 66.95, 67.05)));
        // Inside the bounds of a triangle but beyond its slanted edge.
        let t = Polygon::new(vec![loc(0.0, 0.0), loc(0.0, 1.0), loc(1.0, 0.0)]).unwrap();
        assert!(!t.intersects(&cell(0.8, 0.9, 0.8, 0.9)));
        assert!(t.intersects(&cell(0.4, 0.45, 0.4, 0.45)));
    }

    /// Around Taveuni, Fiji, which longitude 180 runs through: 179.8 to -179.7.
    fn across_180() -> Polygon {
        Polygon::parse("-17.1,179.8;-17.1,-179.7;-16.6,-179.7;-16.6,179.8").unwrap()
    }

    #[test]
    fn a_polygon_may_cross_the_antimeridian() {
        let p = across_180();
        assert!(!p.is_plain());
        for lon in [179.81, 179.99, 180.0, -180.0, -179.99, -179.71] {
            assert!(p.contains(&loc(-16.8, lon)), "{lon}");
        }
        for lon in [179.79, -179.69, 0.0, 90.0] {
            assert!(!p.contains(&loc(-16.8, lon)), "{lon}");
        }
        let (center, radius) = enclosing_circle(std::slice::from_ref(&p));
        assert!((center.lon - -179.95).abs() < 1e-9, "{center:?}");
        assert!(radius < 50_000.0, "{radius}");
        // The cells of both sides, each corner's among them.
        let prefixes = shard_prefixes(std::slice::from_ref(&p)).unwrap();
        for v in p.vertices() {
            let cell = geo::shard_prefix_of(&geo::encode_location(v).unwrap());
            assert!(prefixes.contains(&cell), "{cell}: {prefixes:?}");
        }
        assert!(prefixes.len() < 12, "{prefixes:?}");

        // Drawn starting on the other side, it is the same area.
        let q = Polygon::parse("-16.6,-179.7;-16.6,179.8;-17.1,179.8;-17.1,-179.7").unwrap();
        assert_eq!(shard_prefixes(&[q]).unwrap(), prefixes);
        // One that only touches the line does not cross it.
        let east = Polygon::parse("0,180;0,-179;1,-179").unwrap();
        assert_eq!(east.rings.len(), 1);
        assert!(east.contains(&loc(0.2, -179.5)));
    }

    #[test]
    fn several_polygons_are_one_area() {
        // Two islands with sea between them, the second across 180.
        let west = "-17.9,178.2;-17.9,178.6;-17.6,178.6;-17.6,178.2";
        let area = Polygons::parse(&format!(
            "{west}|-17.1,179.8;-17.1,-179.7;-16.6,-179.7;-16.6,179.8"
        ))
        .unwrap();
        assert!(contains(&area, &loc(-17.7, 178.4)));
        assert!(contains(&area, &loc(-16.8, -179.9)));
        assert!(!contains(&area, &loc(-17.3, 179.3)));
        let (center, radius) = enclosing_circle(&area);
        assert!(
            radius < 150_000.0 && center.lon > 179.0,
            "{center:?} {radius}"
        );
        for part in area.iter() {
            let own = shard_prefixes(std::slice::from_ref(part)).unwrap();
            let all = shard_prefixes(&area).unwrap();
            assert!(own.iter().all(|cell| all.contains(cell)));
        }

        // Where two overlap counts as inside, not as a hole.
        let overlap = Polygons::parse("0,0;0,2;2,2;2,0|1,1;1,3;3,3;3,1").unwrap();
        assert!(contains(&overlap, &loc(1.5, 1.5)));

        let json = serde_json::to_value(&area).unwrap();
        assert_eq!(json[0][0], serde_json::json!([-17.9, 178.2]));
        assert_eq!(serde_json::from_value::<Polygons>(json).unwrap(), area);
    }

    #[test]
    fn bad_areas_are_refused() {
        let small = "0,0;0,0.1;0.1,0.1";
        let refused = |text: &str| Polygons::parse(text).unwrap_err().to_string();
        assert!(refused("").contains("at least 3"));
        assert!(refused(&format!("{small}|")).contains("at least 3"));
        assert!(refused(&vec![small; MAX_PARTS + 1].join("|")).contains("parts"));
        assert!(refused(&format!("{small}|0,20;0,20.1;0.1,20.1")).contains("too large"));
        assert!(refused(&format!("{small}|0,180;0,179.9;0.1,179.9")).contains("too large"));
        assert!(serde_json::from_str::<Polygons>("[]").is_err());
        // Six rings of 90 corners are too many together.
        let ring: Vec<String> = (0..90)
            .map(|i| {
                let a = i as f64 / 90.0 * std::f64::consts::TAU;
                format!("{},{}", a.sin() * 0.1, a.cos() * 0.1)
            })
            .collect();
        let ring = ring.join(";");
        assert!(Polygons::parse(&[&ring[..]; 5].join("|")).is_ok());
        assert!(refused(&[&ring[..]; 6].join("|")).contains("together"));
    }
}
