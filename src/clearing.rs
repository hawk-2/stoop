//! Findings about clearing: a player walked into someone and died, so which corners to clear next
//! time, in which order. The spots guides say enemies hold are in `data/clearing.json` and the
//! rules in `docs/clearing.md`.

use crate::{
    fights::{agent, Fight, READY_DEG, STEP_IN_MS},
    finding::{Finding, Mark, Tone, Topic},
    ground::units,
    guides::{closest, spots, Spot, AT},
    model::{position, text, Point},
    sight::Walls,
    watch::{Watch, FRESH_MS},
};

/// The walk in that the order is worked out for, and how often it is read. A multiple of the
/// 125 ms every upload keeps.
const APPROACH_MS: i64 = 3000;
const STEP_MS: i64 = 250;
/// Spots further than this aren't part of clearing a corner.
const RANGE: f64 = 3500.0;
/// More corners than this is too many to remember. The spot that killed the player is one of them.
const MOST: usize = 4;
/// A spot this far off the way the player walks can only be seen by peeking it.
const PEEK_DEG: f64 = 45.0;

/// A spot as it came into view on a walk.
pub struct Opened<'a> {
    pub spot: &'a Spot,
    pub head: Point,
    /// Which of the walk's points it was first seen from.
    pub from: usize,
}

/// The spots that come into view along a walk, in the order to clear them: as they open, and the
/// closest first when several open together. `walk` is where the eyes were.
pub fn order<'a>(walls: &Walls, spots: &'a [Spot], walk: &[Point]) -> Vec<Opened<'a>> {
    let mut opened: Vec<_> = spots
        .iter()
        .filter_map(|spot| {
            let head = spot.head()?;
            let sees = |eye: &Point| units(*eye, head) <= RANGE && walls.clear(*eye, head);
            let from = walk.iter().position(sees)?;
            Some(Opened { spot, head, from })
        })
        .collect();
    let far = |o: &Opened| units(walk[o.from], o.head);
    opened.sort_by(|a, b| a.from.cmp(&b.from).then(far(a).total_cmp(&far(b))));
    opened
}

/// Degrees from a heading round to a point, positive to the right.
fn turn(from: Point, heading: f64, to: Point) -> f64 {
    let bearing = (to.y - from.y).atan2(to.x - from.x).to_degrees();
    (bearing - heading + 180.0).rem_euclid(360.0) - 180.0
}

/// What to do next time: the corners before it in order, then the one that mattered.
fn advice(before: &[String], last: &str, peek: Option<&str>) -> String {
    let last = match peek {
        Some(side) => format!("peek {side} {last}"),
        None => format!("aim {last}"),
    };
    if before.is_empty() {
        let (first, rest) = last.split_at(1);
        return format!(
            "{}{rest} first, crosshair at head height.",
            first.to_uppercase()
        );
    }
    format!(
        "Clear {}, then {last}, crosshair at head height.",
        before.join(", then ")
    )
}

pub fn findings(watch: &Watch, fights: &[Fight]) -> Vec<Finding> {
    let map = text(&watch.input.parsed.manifest["map"]).unwrap_or_default();
    let spots = spots(map);
    // Enemies who came to the player are in `ambush`. With the crosshair already on the angle,
    // the clearing was fine and the aim is what to look at.
    fights
        .iter()
        .filter(|f| f.died && f.first.stepped && !f.snuck_up && f.first.off > READY_DEG)
        .filter_map(|fight| corner(watch, spots, fight))
        .collect()
}

fn corner(watch: &Watch, spots: &[Spot], fight: &Fight) -> Option<Finding> {
    let input = watch.input;
    let (story, player, first, t) = (fight.story, fight.player, &fight.first, fight.first.seen);
    let (killer, missed_by) = closest(spots, position(&input.tracks[&fight.opponent], t))?;
    let known = missed_by <= AT;

    let start = story.live.max(t - APPROACH_MS);
    let mut walk: Vec<Point> = (start.div_euclid(STEP_MS) + 1..=(t - 1).div_euclid(STEP_MS))
        .filter_map(|i| watch.eye(player, i * STEP_MS))
        .map(|eye| eye.at)
        .collect();
    walk.push(first.eye.at);
    // What the player or a teammate had just looked at needs no clearing.
    let watched = |head: Point| {
        let mut team = watch.mates(story, player, t);
        team.push(player);
        team.into_iter()
            .any(|id| watch.last_look(story, id, head, t, FRESH_MS).is_some())
    };
    let mut before: Vec<_> = order(watch.walls, spots, &walk)
        .into_iter()
        .filter(|o| !std::ptr::eq(o.spot, killer))
        // Gone from view again by the time of the fight: another corner, already passed.
        .filter(|o| watch.walls.clear(first.eye.at, o.head))
        // Further away than the enemy: next in line, not before them.
        .filter(|o| units(first.eye.at, o.head) < units(first.eye.at, first.spot))
        .filter(|o| !watched(o.head))
        .collect();
    before.truncate(MOST - 1);

    let who = agent(input, fight.opponent);
    let name = match known {
        true => killer.label(),
        false => format!("near {}", killer.label()),
    };
    let far = units(first.eye.at, first.spot) / 100.0;
    let was = position(&input.tracks[&player], t - STEP_IN_MS);
    let heading = (first.eye.at.y - was.y)
        .atan2(first.eye.at.x - was.x)
        .to_degrees();
    let off = turn(first.eye.at, heading, first.spot);
    let peek = (off.abs() >= PEEK_DEG).then_some(if off > 0.0 { "right" } else { "left" });
    let last = match known {
        true => format!("at {name}"),
        false => name.clone(),
    };
    let names: Vec<_> = before.iter().map(|o| o.spot.label()).collect();

    let heads = before.iter().map(|o| (o.head, o.spot.label()));
    let mut marks: Vec<_> = heads
        .chain([(first.spot, name.clone())])
        .enumerate()
        .map(|(i, (at, name))| Mark::Step {
            at,
            order: i + 1,
            name,
        })
        .collect();
    marks.push(Mark::Aim { at: first.spot, t });
    Some(Finding {
        kind: "clear_order",
        topic: Topic::Angle,
        tone: Tone::Fix,
        player,
        opponent: Some(fight.opponent),
        round: Some(story.number),
        duel: fight.duel,
        t,
        until: Some(fight.end),
        severity: if known { 0.55 } else { 0.4 } + 0.05 * before.len() as f64,
        title: "How to clear this corner".into(),
        detail: format!(
            "{who} was {}{name}, {far:.0} m away and {:.0}° off your crosshair.{}",
            if known { "at " } else { "" },
            first.off,
            match known && killer.common {
                true => " Guides call it a common spot.",
                false => "",
            }
        ),
        better: Some(advice(&names, &last, peek)),
        reasons: Vec::new(),
        numbers: vec![
            ("off_deg", first.off),
            ("distance_m", far),
            ("clear_first", before.len() as f64),
            ("known_spot_m", missed_by / 100.0),
        ],
        marks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spot(name: &str, x: f64, y: f64) -> Spot {
        Spot {
            name: name.into(),
            site: "A".into(),
            at: (x, y, Some(0.0)),
            common: true,
        }
    }

    fn at(x: f64, y: f64, z: f64) -> Point {
        Point { x, y, z }
    }

    #[test]
    fn corners_are_cleared_as_they_open_and_the_closest_first() {
        // A wall along x = 500 up to y = 0. The walk goes up x = 0 and sees past it from y = 0.
        let wall = [
            [[500., -3000., 0.], [500., 0., 0.], [500., 0., 400.]],
            [[500., -3000., 0.], [500., 0., 400.], [500., -3000., 400.]],
        ];
        let walls = Walls::new(wall.into());
        let spots = [
            spot("Far", 2500.0, 0.0),
            spot("Close", 800.0, 100.0),
            spot("Open", -900.0, 0.0),
            spot("Hidden", 600.0, -2500.0),
            spot("Too far", 9000.0, 100.0),
        ];
        let walk = [-1000.0, 50.0, 60.0].map(|y| at(0.0, y, 160.0));
        let names: Vec<_> = order(&walls, &spots, &walk)
            .iter()
            .map(|o| (o.spot.name.as_str(), o.from))
            .collect();
        assert_eq!(names, [("Open", 0), ("Close", 1), ("Far", 1)]);
    }

    #[test]
    fn advice_reads_in_order() {
        assert_eq!(
            advice(
                &["A Box".into(), "A Door".into()],
                "at A Stairs",
                Some("left")
            ),
            "Clear A Box, then A Door, then peek left at A Stairs, crosshair at head height."
        );
        assert_eq!(
            advice(&[], "at A Stairs", None),
            "Aim at A Stairs first, crosshair at head height."
        );
    }

    #[test]
    fn turns_are_positive_to_the_right() {
        let from = at(0.0, 0.0, 0.0);
        assert_eq!(turn(from, 0.0, at(0.0, 10.0, 0.0)).round(), 90.0);
        assert_eq!(turn(from, 170.0, at(-10.0, -1.0, 0.0)).round(), 16.0);
    }
}
