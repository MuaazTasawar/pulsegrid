//! Alert areas drawn as polygons.
//!
//! A polygon's edges are straight lines on a Web Mercator map, the
//! projection of the dashboard's map and of most web maps. So the area an
//! operator draws there is exactly the area whose devices get the alert.
//! All the geometry here works on (longitude, Mercator y) points, where
//! such edges are straight.
//!
//! A polygon is kept simple on purpose: 3 to [`MAX_VERTICES`] corners, no
//! crossing edges, no holes, latitudes within [`MAX_LATITUDE`], and it must
//! not cross the antimeridian. It must also fit inside a circle the circle
//! routing accepts, which is what routing starts from.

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

        let points: Vec<Point> = vertices.iter().map(point_of).collect();
        let n = points.len();
        if (0..n).any(|i| points[i] == points[(i + 1) % n]) {
            return Err(invalid("two corners in a row are the same"));
        }

        let bounds = BoundingBox {
            min_lat: vertices.iter().map(|v| v.lat).fold(f64::INFINITY, f64::min),
            max_lat: vertices
                .iter()
                .map(|v| v.lat)
                .fold(f64::NEG_INFINITY, f64::max),
            min_lon: vertices.iter().map(|v| v.lon).fold(f64::INFINITY, f64::min),
            max_lon: vertices
                .iter()
                .map(|v| v.lon)
                .fold(f64::NEG_INFINITY, f64::max),
        };
        if bounds.max_lon - bounds.min_lon > 180.0 {
            return Err(invalid(
                "it may not cross the antimeridian (longitude 180); split it in two alerts",
            ));
        }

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

        let polygon = Self {
            vertices,
            points,
            bounds,
        };
        let (_, radius) = polygon.enclosing_circle();
        if radius > MAX_RADIUS_METERS {
            return Err(invalid(&format!(
                "it is too large: it must fit within {} km of its centre",
                MAX_RADIUS_METERS / 1000.0
            )));
        }
        Ok(polygon)
    }

    /// The corners, in the order given.
    pub fn vertices(&self) -> &[Location] {
        &self.vertices
    }

    /// The smallest latitude/longitude rectangle around the polygon.
    pub fn bounds(&self) -> BoundingBox {
        self.bounds
    }

    /// A circle that contains the whole polygon: the centre of its bounds
    /// on the map, and a little more than the farthest point of its edges.
    /// Routing and database queries start from it, then keep only what is
    /// inside the polygon.
    pub fn enclosing_circle(&self) -> (Location, f64) {
        let b = self.bounds;
        let y = (mercator_y(b.min_lat) + mercator_y(b.max_lat)) / 2.0;
        let center = Location {
            lat: latitude_of(y),
            lon: (b.min_lon + b.max_lon) / 2.0,
        };
        let n = self.points.len();
        let mut farthest: f64 = 0.0;
        for i in 0..n {
            let (a, c) = (self.points[i], self.points[(i + 1) % n]);
            for s in 0..SAMPLES_PER_EDGE {
                let t = s as f64 / SAMPLES_PER_EDGE as f64;
                let lat = latitude_of(a.y + (c.y - a.y) * t);
                let lon = a.x + (c.x - a.x) * t;
                farthest = farthest.max(geo::haversine_distance_meters(
                    center.lat, center.lon, lat, lon,
                ));
            }
        }
        (center, farthest * 1.01 + 10.0)
    }

    /// Whether a point lies inside the polygon (ray casting). A point
    /// exactly on an edge may count either way. The database runs the same
    /// test with the numbers from [`Polygon::edges`].
    pub fn contains(&self, location: &Location) -> bool {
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

    /// The edges as four columns: Mercator y and longitude of each edge's
    /// start, then of its end. What the database's polygon test is given.
    pub fn edges(&self) -> [Vec<f64>; 4] {
        let n = self.points.len();
        let mut out: [Vec<f64>; 4] = Default::default();
        for i in 0..n {
            let (a, b) = (self.points[i], self.points[(i + 1) % n]);
            out[0].push(a.y);
            out[1].push(a.x);
            out[2].push(b.y);
            out[3].push(b.x);
        }
        out
    }

    /// Whether the polygon reaches into a latitude/longitude rectangle,
    /// such as a shard's cell. Touching its border counts.
    pub fn intersects(&self, cell: &BoundingBox) -> bool {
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

    /// Every shard prefix whose cell the polygon reaches: the cells of its
    /// enclosing circle, kept when the polygon reaches them. Sorted.
    pub fn shard_prefixes(&self) -> Result<Vec<String>, AppError> {
        let (center, radius) = self.enclosing_circle();
        let mut kept = Vec::new();
        for prefix in geo::shard_prefixes_for_radius(&center, radius)? {
            if self.intersects(&geo::cell_bounds(&prefix)?) {
                kept.push(prefix);
            }
        }
        Ok(kept)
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
                vec![loc(10.0, 179.0), loc(10.0, -179.0), loc(11.0, -179.0)],
                "antimeridian",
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
        let (center, radius) = p.enclosing_circle();
        let n = p.points.len();
        for i in 0..n {
            let (a, b) = (p.points[i], p.points[(i + 1) % n]);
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
}
