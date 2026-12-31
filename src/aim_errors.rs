//! The specific aim mistakes of each player in each duel, for `findings.json`.
//!
//! Every shot is judged by where the crosshair and the bullet were beside the opponent's body, so
//! a miss gets the cause the numbers support or none at all. The rules, what they were tried on
//! and what they can't see are in docs/aim-errors.md. They are provisional (docs/math-review.md).

use crate::{
    aim_metrics::{Scene, View},
    combat::{Duel, Shot, KILL_MATCH_MS},
    finding::{Finding, Tone, Topic},
    habits::{moving_costs, speed, MOVING_MPS},
    insights::{assign_shots, DuelShot, Inputs},
    model::{aim_error, integer, list, nearest, pid, position, round, round_at, Id, Point, Sample},
    story::duel_id,
};
use serde_json::Value;
use std::collections::BTreeMap;

/// Half the width of a body, and how far it reaches above and below the centre of the head, in cm.
const BODY_HALF_WIDTH: f64 = 25.0;
const ABOVE_HEAD: f64 = 15.0;
const BELOW_HEAD: f64 = 150.0;
/// A shot further to the side than this wasn't meant for this opponent, in cm.
const NOT_AT_THEM: f64 = 200.0;
/// A head's width in cm: the unit a miss is told in.
const HEAD_CM: f64 = 20.0;
/// A player shoots at where the opponent was on their screen, which is this far behind the server.
/// The true delay isn't recorded, so a miss to a side must be one at both ends of the range.
const SEEN_LATE_MS: [i64; 2] = [40, 110];
const SEEN_LATE_MID_MS: i64 = 70;
/// The stretch an opponent's speed is measured over.
const TARGET_SPEED_MS: i64 = 100;
/// Shots further apart than this belong to different bursts (docs/metrics.md, section 5).
const BURST_GAP_MS: i64 = 200;
/// Bursts this long are judged as a spray, from this shot on, when this many of those missed.
const SPRAY_SHOTS: usize = 5;
const SPRAY_FROM: usize = 3;
const SPRAY_MISSES: usize = 3;
/// A crosshair this far below the centre of the head is on the chest or lower, in cm.
const BODY_LEVEL: f64 = 25.0;
/// The opponent is on screen within this angle of the crosshair (half of the game's 103 degrees).
const ON_SCREEN_DEG: f64 = 51.5;
/// Slower than three in four of the measured reactions.
const SLOW_REACTION_MS: i64 = 350;
/// The crosshair was this far to a side when the opponent came into view.
const PLACED_WIDE_DEG: f64 = 10.0;
/// On the body for this long before the first shot.
const WAITED_MS: i64 = 250;
/// In view and on screen for this long before dying without a shot.
const NO_SHOT_MS: i64 = 500;
/// Looking away or behind a wall for no longer than this doesn't restart those two.
const GAP_MS: i64 = 50;

/// Where something pointed beside the opponent's head, in cm at their distance: right and up are positive.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Offset {
    side: f64,
    up: f64,
}

impl Offset {
    fn new(yaw: f64, pitch: f64, eye: Point, head: Point) -> Option<Self> {
        let [_, right, above] = aim_error(yaw, pitch, eye, head)?;
        let delta = head.minus(eye);
        let distance = delta.dot(delta).sqrt();
        let cm = |angle: f64| -angle.clamp(-89.0, 89.0).to_radians().tan() * distance;
        Some(Self {
            side: cm(right),
            up: cm(above),
        })
    }

    fn beside(&self) -> bool {
        self.side.abs() > BODY_HALF_WIDTH
    }

    fn on_body(&self) -> bool {
        !self.beside() && (-BELOW_HEAD..=ABOVE_HEAD).contains(&self.up)
    }
}

/// What made a shot miss.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Cause {
    /// The crosshair was beside the body by this much.
    Side(f64),
    /// Over the head, or under the feet when negative.
    Height(f64),
    /// The crosshair was on the body and the bullet left it by this much.
    Spread(f64),
}

/// `seen` is the crosshair for each end of the delay range, `mid` for the middle of it, and
/// `bullet` where the bullet went. `None` when the numbers don't say why it missed.
fn cause(seen: [Offset; 2], mid: Offset, bullet: Offset) -> Option<Cause> {
    let [a, b] = seen;
    if a.beside() && b.beside() && a.side * b.side > 0.0 {
        // The smaller of the two, so the miss is at least this big.
        let side = if a.side.abs() < b.side.abs() {
            a.side
        } else {
            b.side
        };
        return (side.abs() <= NOT_AT_THEM).then_some(Cause::Side(side));
    }
    if [a, b, mid].iter().all(Offset::on_body) {
        let stray = (bullet.side - mid.side).hypot(bullet.up - mid.up);
        return (!bullet.on_body()).then_some(Cause::Spread(stray));
    }
    if !a.beside() && !b.beside() && (mid.up > ABOVE_HEAD || mid.up < -BELOW_HEAD) {
        return Some(Cause::Height(mid.up));
    }
    None
}

/// A missed shot at an opponent in plain view.
struct Miss {
    t: i64,
    cause: Option<Cause>,
    /// How fast the opponent ran across the view, in metres a second. Positive: to the right.
    crossing: f64,
    distance_m: f64,
}

/// One player against one opponent in one duel.
struct Side<'a> {
    view: View<'a>,
    scene: &'a Scene<'a>,
    shots: Vec<DuelShot<'a>>,
}

impl Side<'_> {
    fn sees(&self, t: i64) -> bool {
        // Without a mesh nothing is known to be hidden.
        self.scene.walls.is_none_or(|walls| {
            nearest(self.view.player, t).is_some_and(|s| self.view.sees(walls, s))
        })
    }

    fn head(&self, t: i64) -> Point {
        self.view.stances.head(self.view.opponent, t)
    }

    /// Where the crosshair was at a shot, with the opponent as they were `late` ms before it.
    fn crosshair(&self, shot: &Shot, late: i64) -> Option<Offset> {
        let view = &shot.e["view"];
        Offset::new(
            view["yaw"].as_f64()?,
            view["pitch"].as_f64()?,
            Point::from_json(&shot.e["eye"])?,
            self.head(shot.t - late),
        )
    }

    fn miss(&self, shot: &DuelShot) -> Option<Miss> {
        let (e, t) = (shot.shot.e, shot.shot.t);
        // A shotgun's pellets don't have one place they went.
        let [direction] = list(&e["directions"]) else {
            return None;
        };
        if shot.shot.hit || shot.weapon == "Melee" || !self.sees(t) {
            return None;
        }
        let eye = Point::from_json(&e["eye"])?;
        let to = Point::from_json(direction)?;
        let bullet = Offset::new(
            to.y.atan2(to.x).to_degrees(),
            to.z.atan2(to.x.hypot(to.y)).to_degrees(),
            eye,
            self.head(t - SEEN_LATE_MID_MS),
        )?;
        let [near, far] = SEEN_LATE_MS;
        let cause = cause(
            [
                self.crosshair(shot.shot, near)?,
                self.crosshair(shot.shot, far)?,
            ],
            self.crosshair(shot.shot, SEEN_LATE_MID_MS)?,
            bullet,
        );
        let seen_at = t - SEEN_LATE_MID_MS;
        let step = position(self.view.opponent, seen_at)
            .minus(position(self.view.opponent, seen_at - TARGET_SPEED_MS));
        let delta = self.head(seen_at).minus(eye);
        let bearing = delta.y.atan2(delta.x);
        let across = step.y * bearing.cos() - step.x * bearing.sin();
        Some(Miss {
            t,
            cause,
            crossing: across / 100.0 / (TARGET_SPEED_MS as f64 / 1000.0),
            distance_m: delta.dot(delta).sqrt() / 100.0,
        })
    }

    /// How long something held without a break until `t`, looking back no further than `earliest`.
    fn held(&self, t: i64, earliest: i64, test: impl Fn(&Sample) -> bool) -> i64 {
        let end = self.view.player.partition_point(|s| s.t <= t);
        let mut since = t;
        for s in self.view.player[..end].iter().rev() {
            if s.t < earliest || since - s.t > GAP_MS {
                break;
            }
            if test(s) {
                since = s.t;
            }
        }
        t - since
    }

    fn on_target(&self, s: &Sample) -> bool {
        Offset::new(
            s.yaw,
            s.pitch,
            self.view.eye(s),
            self.head(s.t - SEEN_LATE_MID_MS),
        )
        .is_some_and(|o| o.on_body())
            && self
                .scene
                .walls
                .is_none_or(|walls| self.view.sees(walls, s))
    }

    fn on_screen(&self, s: &Sample) -> bool {
        self.view
            .error(s)
            .is_some_and(|([error, ..], _)| error <= ON_SCREEN_DEG)
            && self
                .scene
                .walls
                .is_some_and(|walls| self.view.sees(walls, s))
    }
}

fn left_right(side: f64) -> &'static str {
    if side < 0.0 {
        "left"
    } else {
        "right"
    }
}

fn heads(cm: f64) -> String {
    let heads = cm.abs() / HEAD_CM;
    if heads < 1.05 {
        "1 head".into()
    } else if heads < 9.95 {
        format!("{} heads", round(heads, 1))
    } else {
        format!("{heads:.0} heads")
    }
}

/// 0 at `from`, 1 at `to`.
fn scale(value: f64, from: f64, to: f64) -> f64 {
    ((value - from) / (to - from)).clamp(0.0, 1.0)
}

struct Told {
    kind: &'static str,
    t: i64,
    until: Option<i64>,
    severity: f64,
    title: &'static str,
    detail: String,
    better: &'static str,
    numbers: Vec<(&'static str, f64)>,
}

/// The first shot of a duel, when it missed.
fn first_shot(side: &Side, row: &Value) -> Option<Told> {
    let shot = side.shots.first()?;
    let miss = side.miss(shot)?;
    let mps = speed(side.view.player, shot.shot.t).unwrap_or(0.0);
    let running = mps > MOVING_MPS && moving_costs(shot.weapon, miss.distance_m);
    let flick = &row["flick"];
    let early_ms = integer(&flick["settle_ms"])
        .zip(integer(&flick["onset_ms"]))
        .map(|(settle, onset)| onset + settle - miss.t)
        .filter(|&early| early > 0);
    let (kind, cm, title, detail, better) = match miss.cause? {
        Cause::Spread(cm) if running => (
            "moving_shot",
            cm,
            "Movement inaccuracy",
            format!(
                "On target, but you were moving at {mps:.1} m/s, so the bullet landed {} off.",
                heads(cm)
            ),
            "Counter-strafe before your first shot.",
        ),
        // A still first shot that strays is the gun's own spread, not a mistake.
        Cause::Spread(_) => return None,
        Cause::Height(cm) if cm > 0.0 => (
            "aimed_high",
            cm,
            "First shot too high",
            format!("Your crosshair was {} too high.", heads(cm)),
            "Bring your crosshair down to head height before you shoot.",
        ),
        Cause::Height(cm) => (
            "aimed_low",
            cm + BELOW_HEAD,
            "First shot too low",
            "Your crosshair was below their feet.".into(),
            "Keep your crosshair at head height.",
        ),
        Cause::Side(cm) => {
            let onset = integer(&flick["onset_ms"]).and_then(|t| nearest(side.view.player, t));
            let start = onset.and_then(|s| side.view.error(s)).map(|(e, _)| e[1]);
            let own_turn = flick["turned_deg"].as_f64() > flick["target_moved_deg"].as_f64();
            let past = start.map(|head_right| head_right * cm > 0.0);
            let moving = miss.crossing.abs() > MOVING_MPS;
            let trailing = miss.crossing * cm < 0.0;
            let amount = heads(cm);
            match past {
                Some(true) if own_turn => (
                    "overflicked",
                    cm,
                    "Overflicked",
                    format!(
                        "You flicked past them and fired {amount} too far {}.",
                        left_right(cm)
                    ),
                    "Flick a little shorter, then micro-adjust before you shoot.",
                ),
                Some(false) if own_turn => (
                    "stopped_short",
                    cm,
                    "Underflicked",
                    early_ms.map_or_else(
                        || {
                            format!(
                                "You fired with your crosshair still {amount} {} of them.",
                                left_right(cm)
                            )
                        },
                        |ms| {
                            format!(
                                "You fired {amount} {} of them, {ms} ms before you were on target.",
                                left_right(cm)
                            )
                        },
                    ),
                    "Finish the flick, then shoot.",
                ),
                _ if moving && trailing => (
                    "behind_target",
                    cm,
                    "Shot behind a moving target",
                    format!(
                        "They moved {} at {:.1} m/s and your shot went {amount} behind.",
                        left_right(miss.crossing),
                        miss.crossing.abs()
                    ),
                    "Track them first, then shoot.",
                ),
                _ if moving => (
                    "ahead_of_target",
                    cm,
                    "Led a moving target",
                    format!(
                        "They moved {} at {:.1} m/s and your shot went {amount} in front.",
                        left_right(miss.crossing),
                        miss.crossing.abs()
                    ),
                    "Guns are hitscan, so aim at them, not ahead.",
                ),
                _ => (
                    "aimed_wide",
                    cm,
                    "First shot wide",
                    format!("Your crosshair was {amount} {} of them.", left_right(cm)),
                    "Line up on them before your first shot.",
                ),
            }
        }
    };
    let mut numbers = vec![
        ("off_heads", cm.abs() / HEAD_CM),
        ("distance_m", miss.distance_m),
        ("speed_mps", mps),
        ("target_speed_mps", miss.crossing.abs()),
    ];
    if let Some(ms) = early_ms {
        numbers.push(("early_ms", ms as f64));
    }
    Some(Told {
        kind,
        t: miss.t,
        until: None,
        severity: 0.6 + 0.4 * scale(cm.abs(), BODY_HALF_WIDTH, 100.0),
        title,
        detail,
        better,
        numbers,
    })
}

/// The first long burst whose later shots mostly missed for one reason.
fn spray(side: &Side) -> Option<Told> {
    let bursts = side
        .shots
        .chunk_by(|a, b| a.weapon == b.weapon && b.shot.t - a.shot.t <= BURST_GAP_MS);
    bursts
        .filter(|burst| burst.len() >= SPRAY_SHOTS)
        .find_map(|burst| spray_of(side, burst))
}

fn spray_of(side: &Side, burst: &[DuelShot]) -> Option<Told> {
    let later = &burst[SPRAY_FROM - 1..];
    let misses: Vec<_> = later.iter().filter_map(|shot| side.miss(shot)).collect();
    if misses.len() < SPRAY_MISSES || misses.len() * 2 < later.len() {
        return None;
    }
    let pick = |test: &dyn Fn(Cause) -> bool| -> Vec<&Miss> {
        misses
            .iter()
            .filter(|m| m.cause.is_some_and(test))
            .collect()
    };
    let above = pick(&|c| matches!(c, Cause::Height(cm) if cm > 0.0));
    let left = pick(&|c| matches!(c, Cause::Side(cm) if cm < 0.0));
    let right = pick(&|c| matches!(c, Cause::Side(cm) if cm > 0.0));
    let spread = pick(&|c| matches!(c, Cause::Spread(_)));
    let main = [above, left, right, spread]
        .into_iter()
        .max_by_key(Vec::len)
        .filter(|main| main.len() >= SPRAY_MISSES && main.len() * 2 > misses.len())?;
    let middle = |values: &mut Vec<f64>| {
        values.sort_by(f64::total_cmp);
        values[values.len() / 2]
    };
    let cm = middle(
        &mut main
            .iter()
            .filter_map(|m| m.cause)
            .map(|c| match c {
                Cause::Side(cm) | Cause::Height(cm) | Cause::Spread(cm) => cm.abs(),
            })
            .collect(),
    );
    let crossing = middle(&mut main.iter().map(|m| m.crossing).collect());
    let mps = middle(
        &mut main
            .iter()
            .filter_map(|m| speed(side.view.player, m.t))
            .chain([0.0])
            .collect(),
    );
    let (n, of, amount) = (main.len(), burst.len(), heads(cm));
    let distance = main[0].distance_m;
    let (kind, title, detail, better) = match main[0].cause? {
        Cause::Height(_) => (
            "spray_climbed",
            "Spray went too high",
            format!("{n} of {of} bullets went over them, by about {amount}."),
            "Pull down more, or burst and reset.",
        ),
        Cause::Side(side) if crossing.abs() > MOVING_MPS && crossing * side < 0.0 => (
            "spray_lost_target",
            "Lost tracking mid-spray",
            format!(
                "They moved {} and {n} of {of} bullets went about {amount} behind.",
                left_right(crossing)
            ),
            "Stop spraying, line up again, then burst.",
        ),
        Cause::Side(side) => (
            "spray_wide",
            "Spray drifted wide",
            format!(
                "{n} of {of} bullets went about {amount} {} of them.",
                left_right(side)
            ),
            "Stop spraying, line up again, then burst.",
        ),
        Cause::Spread(_) if mps > MOVING_MPS && moving_costs(burst[0].weapon, distance) => (
            "spray_moving",
            "Movement inaccuracy while spraying",
            format!(
                "On target, but you were moving at {mps:.1} m/s and {n} of {of} bullets went wide."
            ),
            "Stop or crouch before you spray.",
        ),
        Cause::Spread(_) => (
            "long_spray",
            "Sprayed too long",
            format!(
                "On target at {distance:.0} m, but {n} of {of} bullets missed because of spread."
            ),
            "Burst and reset instead of holding the spray.",
        ),
    };
    Some(Told {
        kind,
        t: main[0].t,
        until: main.last().map(|m| m.t),
        severity: 0.45 + 0.35 * scale(n as f64, SPRAY_MISSES as f64, 12.0),
        title,
        detail,
        better,
        numbers: vec![
            ("off_heads", cm / HEAD_CM),
            ("shots", of as f64),
            ("missed", n as f64),
            ("distance_m", distance),
        ],
    })
}

/// What went wrong between seeing the opponent and the first shot.
fn before_the_shot(side: &Side, row: &Value) -> Vec<Told> {
    let mut told = Vec::new();
    let Some(shot) = side.shots.first().map(|s| s.shot.t) else {
        return told;
    };
    let sight = integer(&row["first_sight_ms"]);
    let at_sight = sight.and_then(|t| {
        let s = side
            .view
            .player
            .get(side.view.player.partition_point(|s| s.t < t))?;
        side.view.error(s)
    });
    let on_screen = at_sight.is_some_and(|([error, ..], _)| error <= ON_SCREEN_DEG);
    if let (Some(seen), Some(([_, right, _], _)), true) = (sight, at_sight, on_screen) {
        if right.abs() >= PLACED_WIDE_DEG {
            // The error says where the head was, so the crosshair was on the other side.
            told.push(Told {
                kind: "placed_wide",
                t: seen,
                until: None,
                severity: 0.35 + 0.35 * scale(right.abs(), PLACED_WIDE_DEG, 40.0),
                title: "Bad crosshair placement",
                detail: format!(
                    "They came into view {:.0}° to the {} of your crosshair.",
                    right.abs(),
                    left_right(right)
                ),
                better: "Pre-aim where they'll come out, not the wall.",
                numbers: vec![("off_deg", right.abs())],
            });
        }
        if let Some(ms) = integer(&row["reaction_ms"]).filter(|&ms| ms >= SLOW_REACTION_MS) {
            told.push(Told {
                kind: "slow_reaction",
                t: seen,
                until: Some(seen + ms),
                severity: 0.4 + 0.35 * scale(ms as f64, SLOW_REACTION_MS as f64, 700.0),
                title: "Slow reaction",
                detail: format!(
                    "They were on your screen for {ms} ms before your crosshair moved to them."
                ),
                better: "Expect a duel on this angle, so you react sooner.",
                numbers: vec![("reaction_ms", ms as f64)],
            });
        }
    }
    let waited = side.held(shot, sight.unwrap_or(i64::MIN), |s| side.on_target(s));
    if side.scene.walls.is_some() && waited >= WAITED_MS {
        told.push(Told {
            kind: "waited",
            t: shot - waited,
            until: Some(shot),
            severity: 0.4 + 0.35 * scale(waited as f64, WAITED_MS as f64, 800.0),
            title: "Hesitated on the shot",
            detail: format!("You were on target for {waited} ms before you fired."),
            better: "Shoot as soon as you're on target.",
            numbers: vec![("waited_ms", waited as f64)],
        });
    }
    told
}

/// Lost after opening on the body, without a hit to the head.
fn body_shot(side: &Side, input: &Inputs, duel: &Duel) -> Option<Told> {
    let shot = side.shots.first().filter(|s| s.shot.hit)?;
    let hits = duel.hits.iter().map(|&i| &input.damage[i]);
    let mine: Vec<_> = hits
        .filter(|d| d.attacker == shot.shooter && d.t <= side.shots.last().map_or(0, |s| s.shot.t))
        .collect();
    if mine.is_empty()
        || mine
            .iter()
            .any(|d| d.region != "body" && d.region != "legs")
    {
        return None;
    }
    let crosshair = side.crosshair(shot.shot, SEEN_LATE_MID_MS)?;
    let low = -crosshair.up;
    (crosshair.on_body() && low >= BODY_LEVEL).then(|| Told {
        kind: "aimed_at_body",
        t: shot.shot.t,
        until: None,
        severity: 0.45 + 0.25 * scale(low, BODY_LEVEL, 70.0),
        title: "Aimed at the body",
        detail: format!(
            "Your first bullet hit, but {} too low for a headshot, and you never hit the head.",
            heads(low)
        ),
        better: "Keep your crosshair at head height.",
        numbers: vec![("off_heads", low / HEAD_CM), ("hits", mine.len() as f64)],
    })
}

/// Died with the opponent on screen and never fired.
fn no_shot(side: &Side, input: &Inputs, player: Id, death: i64, earliest: i64) -> Option<Told> {
    let seen = side.held(death, earliest, |s| side.on_screen(s));
    // Someone shooting at another enemy did fire.
    let fired = input
        .shots
        .iter()
        .any(|s| s.shooter == Some(player) && (death - seen..=death).contains(&s.t));
    (seen >= NO_SHOT_MS && !fired).then(|| Told {
        kind: "no_shot",
        t: death - seen,
        until: Some(death),
        severity: 0.55 + 0.35 * scale(seen as f64, NO_SHOT_MS as f64, 1500.0),
        title: "Never got a shot off",
        detail: format!(
            "They were on your screen for {:.1} s with no wall in the way.",
            seen as f64 / 1000.0
        ),
        better: "Keep your gun out and shoot on sight.",
        numbers: vec![("seen_ms", seen as f64)],
    })
}

pub fn findings(input: &Inputs, scene: &Scene, insights: &Value) -> Vec<Finding> {
    let mut shots: BTreeMap<(usize, Id), Vec<DuelShot>> = BTreeMap::new();
    for shot in assign_shots(input) {
        shots
            .entry((shot.duel, shot.shooter))
            .or_default()
            .push(shot);
    }
    let rows: BTreeMap<_, _> = list(&insights["engagements"])
        .iter()
        .filter_map(|row| Some(((row["duel_id"].as_str()?, row["player_id"].as_str()?), row)))
        .collect();
    let moves = |id: Id| {
        let owned = |c| input.players.owners.get(c) == Some(&id);
        input.parsed.tracks.keys().any(owned)
    };
    let mut found = Vec::new();
    for (i, duel) in input.duels.iter().enumerate() {
        // A practice bot is drawn at its hit points, so nothing can be said about missing it.
        if !moves(duel.a) || !moves(duel.b) {
            continue;
        }
        let current = round_at(input.rounds, duel.first);
        // The duel is over at the first death of either, whoever the killer was.
        let death = input
            .kills
            .iter()
            .filter(|k| k.victim == Some(duel.a) || k.victim == Some(duel.b))
            .map(|k| k.t)
            .find(|t| (duel.first - KILL_MATCH_MS..=duel.end()).contains(t));
        for player in [duel.a, duel.b] {
            let opponent = duel.other(player);
            let Some(view) = scene.view(player, opponent) else {
                continue;
            };
            let mut mine = shots.remove(&(i, player)).unwrap_or_default();
            mine.retain(|s| death.is_none_or(|t| s.shot.t <= t));
            let side = Side {
                view,
                scene,
                shots: mine,
            };
            let id = duel_id(Some(i));
            let name = pid(player);
            let row = id
                .as_deref()
                .and_then(|id| rows.get(&(id, name.as_str())).copied())
                .unwrap_or(&Value::Null);
            let winner = duel.kill.map(|(killer, _)| killer);
            let mut told: Vec<Told> = Vec::new();
            told.extend(first_shot(&side, row));
            told.extend(spray(&side));
            // How a fight began only matters if it wasn't won.
            if winner != Some(player) {
                told.extend(before_the_shot(&side, row));
            }
            if winner == Some(opponent) {
                told.extend(body_shot(&side, input, duel));
                let start = current.map_or(0, |r| r.start);
                told.extend(death.and_then(|t| no_shot(&side, input, player, t, start)));
            }
            // The same mistake costs less in a fight that was won.
            let weight = match winner {
                Some(id) if id == player => 0.5,
                Some(_) => 1.0,
                None => 0.8,
            };
            found.extend(told.into_iter().map(|told| Finding {
                kind: told.kind,
                topic: Topic::Aim,
                tone: Tone::Fix,
                player,
                opponent: Some(opponent),
                round: current.map(|r| r.number),
                duel: Some(i),
                t: told.t,
                until: told.until,
                severity: told.severity * weight,
                title: told.title.into(),
                detail: told.detail,
                better: Some(told.better.into()),
                reasons: Vec::new(),
                numbers: told.numbers,
                marks: Vec::new(),
            }));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(side: f64, up: f64) -> Offset {
        Offset { side, up }
    }

    #[test]
    fn right_and_up_of_the_head_are_positive() {
        let eye = Point {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        };
        let head = Point {
            x: 1000.0,
            y: 0.0,
            z: 0.0,
        };
        // Yaw grows to the right. One degree at 10 m is 17.5 cm.
        let offset = Offset::new(1.0, -1.0, eye, head).unwrap();
        assert!((offset.side - 17.46).abs() < 0.01, "{offset:?}");
        assert!((offset.up + 17.46).abs() < 0.01, "{offset:?}");
        assert!(offset.on_body());
        assert!(Offset::new(2.0, 0.0, eye, head).unwrap().beside());
    }

    #[test]
    fn a_miss_to_the_side_must_be_one_for_every_likely_delay() {
        let bullet = at(60.0, 0.0);
        let side = |a, b| {
            cause(
                [at(a, -20.0), at(b, -20.0)],
                at((a + b) / 2.0, -20.0),
                bullet,
            )
        };
        assert_eq!(side(60.0, 40.0), Some(Cause::Side(40.0)));
        assert_eq!(side(-40.0, -90.0), Some(Cause::Side(-40.0)));
        assert_eq!(side(300.0, 280.0), None);
        // On the body for a slow connection, or on the other side of it.
        assert_eq!(side(60.0, 10.0), None);
        assert_eq!(side(30.0, -30.0), None);
    }

    #[test]
    fn a_bullet_that_leaves_the_crosshair_is_spread() {
        let on = at(5.0, -30.0);
        assert_eq!(
            cause([on, on], on, at(65.0, -30.0)),
            Some(Cause::Spread(60.0))
        );
        // Both on the body and still no hit: something else stopped it, so nothing is claimed.
        assert_eq!(cause([on, on], on, at(10.0, -30.0)), None);
    }

    #[test]
    fn height_only_counts_when_the_side_was_right() {
        let high = at(0.0, 40.0);
        assert_eq!(cause([high, high], high, high), Some(Cause::Height(40.0)));
        let wide = at(50.0, 40.0);
        assert_eq!(cause([wide, wide], wide, wide), Some(Cause::Side(50.0)));
    }

    #[test]
    fn sizes_are_told_in_heads() {
        assert_eq!(heads(-15.0), "1 head");
        assert_eq!(heads(50.0), "2.5 heads");
        assert_eq!(heads(230.0), "12 heads");
    }
}
