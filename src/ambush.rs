//! Findings about being snuck up on: an enemy who came to the player from outside their screen,
//! and why that worked. The rules are in `docs/findings.md`.
//!
//! The player gets the whole story. A teammate gets a finding of their own only when they had the
//! enemy, or the enemy's way in, on screen and nothing else to deal with.

use crate::{
    fights::{agent, off, other_fight, watches, Fight, BUSY_MS},
    finding::{seconds, Finding, Mark, Reason, Tone, Topic},
    ground::units,
    insights::gun,
    model::{position, Id, Point},
    story::{team, Kind},
    traps::{traps, with_article, Watched},
    watch::{Watch, FRESH_MS},
};
use serde_json::Value;
use std::collections::BTreeSet;

/// How often movement is read when looking back. A multiple of the 125 ms every upload keeps.
const STEP_MS: i64 = 250;
/// The enemy's way in is what they walked over this long before they came into view.
const ROUTE_MS: i64 = 10_000;
/// How far back to look for the player's own last look that way.
const MEMORY_MS: i64 = 20_000;
/// A teammate who watched a place this long was holding it. Less is a glance.
const HELD_MS: i64 = 1000;
/// A teammate had the enemy in view for this long, on screen or behind them.
const SAW_MS: i64 = 500;
const OPEN_MS: i64 = 1000;
/// A shot gives the place away for this long. Staying is within this many units of it.
const GIVEN_AWAY_MS: i64 = 8000;
const STAYED: f64 = 200.0;
/// A teammate further than this can't be expected to cover someone, in units.
const COVER: f64 = 2500.0;
/// At most this many teammates are named for one ambush.
const MAX_MATES: usize = 2;
/// A finding about a fight the player survived counts for less.
const SURVIVED: f64 = 0.6;

/// What a teammate did about the enemy's way in, the clearest mistake first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Lapse {
    /// Had the enemy on screen for this long until `t`, and never fired.
    Saw { t: i64, length: i64 },
    /// Was holding the way in, and turned away at `t`, this long before the enemy came through.
    Left { t: i64, gap: i64 },
    /// Was holding it and died at `t`.
    Died { t: i64 },
    /// Had a clear line to the enemy but faced elsewhere.
    Away { t: i64, length: i64 },
}

/// Sampled times in a stretch, latest first.
fn back(from: i64, to: i64) -> impl Iterator<Item = i64> {
    (from.div_euclid(STEP_MS)..=to.div_euclid(STEP_MS))
        .rev()
        .map(|i| i * STEP_MS)
        .filter(move |&t| t >= from)
}

struct Ambush<'a, 'b> {
    watch: &'a Watch<'b>,
    utility: &'a Value,
    fight: &'a Fight<'a>,
    /// When the enemy came into view.
    t: i64,
    /// Times on the enemy's way in, latest first.
    route: Vec<i64>,
}

impl Ambush<'_, '_> {
    fn at(&self, id: Id, t: i64) -> Point {
        position(&self.watch.input.tracks[&id], t)
    }

    fn head(&self, id: Id, t: i64) -> Point {
        self.watch
            .input
            .stances
            .head(&self.watch.input.tracks[&id], t)
    }

    fn name(&self, id: Id) -> String {
        agent(self.watch.input, id)
    }

    /// Whether a player fired, or traded hits with anyone but this enemy, in a stretch.
    fn busy(&self, id: Id, from: i64, to: i64) -> bool {
        let input = self.watch.input;
        let enemy = self.fight.opponent;
        input
            .shots
            .iter()
            .any(|s| s.shooter == Some(id) && (from..=to).contains(&s.t))
            || input.damage.iter().any(|d| {
                (from..=to).contains(&d.t)
                    && ((d.victim == id && d.attacker != enemy) || d.attacker == id)
            })
    }

    /// How long ago the player last fired, if they hadn't moved on since.
    fn given_away(&self) -> Option<i64> {
        let me = self.fight.player;
        let shots = self.watch.input.shots.iter();
        let fired = shots
            .filter(|s| s.shooter == Some(me) && s.t < self.t && gun(&s.e["weapon"]).is_some())
            .map(|s| s.t)
            .next_back()
            .filter(|&t| t >= self.fight.story.live)?;
        let ago = self.t - fired;
        let stayed = units(self.at(me, fired), self.at(me, self.t)) <= STAYED;
        ((HELD_MS..=GIVEN_AWAY_MS).contains(&ago) && stayed).then_some(ago)
    }

    fn lapse(&self, mate: Id) -> Option<Lapse> {
        let (watch, story, enemy) = (self.watch, self.fight.story, self.fight.opponent);
        let died = story
            .moments
            .iter()
            .filter(|m| m.is_death() && m.victim == Some(mate) && m.t <= self.t)
            .map(|m| m.t)
            .next_back();
        let revived = |t: i64| {
            let mut later = story.moments.iter().filter(|m| m.t > t && m.t <= self.t);
            later.any(|m| m.kind == Kind::Revive && m.victim == Some(mate))
        };
        let died = died.filter(|&t| !revived(t));
        let last = died.unwrap_or(self.t);
        let alive: Vec<i64> = self.route.iter().copied().filter(|&t| t < last).collect();
        let seen: Vec<i64> = alive
            .iter()
            .copied()
            .filter(|&t| watches(watch, mate, enemy, t))
            .collect();
        let length = seen.len() as i64 * STEP_MS;
        if let (Some(&t), Some(&first)) = (seen.first(), seen.last()) {
            if length >= SAW_MS {
                let clear = died.is_none() && !self.busy(mate, first - BUSY_MS, t + BUSY_MS);
                return clear.then_some(Lapse::Saw { t, length });
            }
        }
        // The place on the way in they had stopped holding most recently when the enemy came by.
        let left = alive
            .iter()
            .step_by(2)
            .filter_map(|&passed| {
                let spot = self.head(enemy, passed);
                let look = watch.last_look(story, mate, spot, passed, ROUTE_MS)?;
                let held = back(look.t - HELD_MS + 1, look.t).all(|t| {
                    watch
                        .eye(mate, t)
                        .is_some_and(|eye| eye.on_screen(spot) && watch.walls.clear(eye.at, spot))
                });
                held.then_some((passed - look.t, look.t))
            })
            .min();
        if let Some(t) = died {
            let holding = left.is_some_and(|(_, look)| t - look <= FRESH_MS);
            return holding.then_some(Lapse::Died { t });
        }
        if let Some((gap, t)) = left.filter(|&(gap, _)| gap <= FRESH_MS) {
            return (!self.busy(mate, t - BUSY_MS, t + gap)).then_some(Lapse::Left { t, gap });
        }
        let open: Vec<i64> = alive
            .iter()
            .copied()
            .filter(|&t| {
                let spot = self.head(enemy, t);
                watch
                    .eye(mate, t)
                    .is_some_and(|eye| watch.walls.clear(eye.at, spot))
            })
            .collect();
        let length = open.len() as i64 * STEP_MS;
        let (&t, &first) = (open.first()?, open.last()?);
        (length >= OPEN_MS && !self.busy(mate, first - BUSY_MS, t + BUSY_MS))
            .then_some(Lapse::Away { t, length })
    }

    /// The enemy's walk up to where they came into view.
    fn way_in(&self) -> Mark {
        let mut points = vec![self.fight.first.spot];
        points.extend(
            self.route
                .iter()
                .map(|&t| self.head(self.fight.opponent, t)),
        );
        // Standing still adds nothing to a line.
        points.dedup_by(|a, b| units(*a, *b) < 50.0);
        points.reverse();
        Mark::Path {
            points,
            state: "enemy",
            player: self.fight.opponent,
        }
    }

    fn finding(&self) -> Vec<Finding> {
        let (watch, fight, t) = (self.watch, self.fight, self.t);
        let input = watch.input;
        let (story, me, first) = (fight.story, fight.player, &fight.first);
        let who = self.name(fight.opponent);
        let mine = |text: String| Reason {
            player: Some(me),
            text,
        };
        let mut own = Vec::new();
        let mut better = "Check your flank more often, or ask a teammate to hold it.";

        let look = watch.last_look(story, me, first.spot, t, MEMORY_MS);
        let ago = look.map(|look| t - look.t);
        let since_live = t - story.live;
        own.push(mine(match ago {
            Some(ago) if ago <= FRESH_MS => {
                better = "Fall back into cover instead of holding two angles.";
                format!("looked away {} before.", seconds(ago))
            }
            Some(ago) => format!("hadn't checked this side for {}.", seconds(ago)),
            None if since_live <= MEMORY_MS => "never checked this side.".into(),
            None => format!("hadn't checked this side for over {}.", seconds(MEMORY_MS)),
        }));
        let other = other_fight(watch, fight);
        let fired = self.given_away();
        if let Some(ago) = fired {
            better = "Reposition after you shoot.";
            own.push(mine(format!(
                "fired {} before and didn't reposition.",
                seconds(ago)
            )));
        }
        if let Some(other) = other {
            better = "Get a teammate to hold your flank before you take a duel here.";
            let text = format!("were already fighting {}.", self.name(other));
            own.insert(0, mine(text));
        }

        let side = team(input, me);
        let mates = story.present.iter().copied();
        let mates = mates.filter(|&id| id != me && team(input, id) == side);
        let mut lapses: Vec<_> = mates.filter_map(|id| Some((self.lapse(id)?, id))).collect();
        lapses.sort();
        lapses.truncate(MAX_MATES);
        let mut shared: Vec<_> = lapses
            .iter()
            .map(|&(lapse, id)| {
                let text = match lapse {
                    Lapse::Saw { length, .. } => {
                        format!(
                            "had them on screen for {} and didn't shoot.",
                            seconds(length)
                        )
                    }
                    Lapse::Left { gap, .. } => format!(
                        "was holding this flank, but looked away {} too early.",
                        seconds(gap)
                    ),
                    Lapse::Died { t: died } => format!(
                        "was holding this flank, died {} before, and nobody took over.",
                        seconds(t - died)
                    ),
                    Lapse::Away { length, .. } => format!(
                        "could have seen them for {}, but was looking elsewhere.",
                        seconds(length)
                    ),
                };
                let player = Some(id);
                Reason { player, text }
            })
            .collect();
        let near = watch
            .mates(story, me, t)
            .into_iter()
            .map(|id| (units(self.at(me, t), self.at(id, t)), id))
            .min_by(|a, b| a.0.total_cmp(&b.0));
        let nobody = shared.is_empty();
        if nobody {
            shared.push(match near {
                None => {
                    better = "With nobody left to hold your flank, keep a wall behind you.";
                    mine("were the last one alive.".into())
                }
                Some((far, _)) if far > COVER => {
                    if other.is_none() && fired.is_none() {
                        better = "Play closer to a teammate.";
                    }
                    mine(format!(
                        "were {:.0} m from the closest teammate.",
                        far / 100.0
                    ))
                }
                Some((far, id)) => Reason {
                    player: None,
                    text: format!(
                        "Nobody was holding this flank. {} was closest, {:.0} m away.",
                        self.name(id),
                        far / 100.0
                    ),
                },
            });
        }

        // One that went off is a warning, which `known` tells.
        let window = (t - ROUTE_MS, t);
        let set = traps(watch, self.utility, story, side, fight.opponent, window);
        let went_off = set.iter().any(|x| matches!(x.watched, Watched::WentOff(_)));
        let trap = set
            .iter()
            .find(|x| x.watched != Watched::Elsewhere || nobody);
        let mut trap_mark = None;
        if let Some(trap) = trap.filter(|_| !went_off) {
            let what = with_article(trap.ability);
            let text = match trap.watched {
                Watched::Missed => format!("had {what} here, but it didn't go off."),
                Watched::Elsewhere => format!("had {what} watching somewhere else."),
                _ => format!("had {what} here."),
            };
            let player = Some(trap.owner);
            shared.push(Reason { player, text });
            if trap.watched != Watched::Elsewhere {
                trap_mark = Some(Mark::Spot {
                    at: trap.at,
                    state: "trap",
                    player,
                });
            }
        }

        let far = units(first.eye.at, first.spot) / 100.0;
        let from = if first.off >= 135.0 {
            "behind you"
        } else {
            "the side"
        };
        let at_hit = watch
            .eye(me, fight.hit)
            .and_then(|eye| off(eye, self.head(fight.opponent, fight.hit)));
        let mut numbers = vec![
            ("off_deg", first.off),
            ("distance_m", far),
            ("seen_to_hit_ms", (fight.hit - t) as f64),
        ];
        numbers.extend(at_hit.map(|off| ("off_at_hit_deg", off)));
        numbers.extend(ago.map(|ago| ("own_check_ms_ago", ago as f64)));
        numbers.extend(fired.map(|ago| ("fired_ms_ago", ago as f64)));
        numbers.extend(near.map(|(far, _)| ("teammate_m", far / 100.0)));
        let weight = if other.is_some() { 0.5 } else { 0.65 };
        let survived = if fight.died { 1.0 } else { SURVIVED };
        let mut marks = vec![
            self.way_in(),
            Mark::Spot {
                at: first.eye.at,
                state: "stood",
                player: Some(me),
            },
            Mark::Spot {
                at: first.spot,
                state: "enemy",
                player: Some(fight.opponent),
            },
        ];
        // The place that mattered stays last.
        if let Some(mark) = trap_mark {
            marks.insert(1, mark);
        }
        own.append(&mut shared);
        let mut found = vec![Finding {
            kind: "snuck_up_on",
            topic: Topic::Angle,
            tone: Tone::Fix,
            player: me,
            opponent: Some(fight.opponent),
            round: Some(story.number),
            duel: fight.duel,
            t,
            until: Some(fight.end),
            severity: (weight + 0.2 * first.off / 180.0) * survived,
            title: "Flanked".into(),
            detail: format!("{who} came from {from}, {far:.0} m away."),
            better: Some(better.into()),
            reasons: own,
            numbers,
            marks,
        }];
        found.extend(
            lapses
                .iter()
                .filter_map(|&(lapse, id)| self.let_past(lapse, id)),
        );
        found
    }

    /// The same moment for the teammate who could have stopped it.
    fn let_past(&self, lapse: Lapse, mate: Id) -> Option<Finding> {
        let fight = self.fight;
        let (victim, who) = (self.name(fight.player), self.name(fight.opponent));
        let (t, text, better, severity) = match lapse {
            Lapse::Saw { t, length } => (
                t,
                format!("{who} was on your screen for {}", seconds(length)),
                "Shoot, or call the flank.",
                0.5,
            ),
            Lapse::Left { t, .. } => (
                t,
                format!("You stopped holding the angle {who} flanked through"),
                "Get a teammate to take over before you leave the angle.",
                0.4,
            ),
            // Facing elsewhere can be right: they may have had an angle of their own.
            Lapse::Died { .. } | Lapse::Away { .. } => return None,
        };
        let after = seconds(fight.hit - t);
        let what = if fight.died { "killed" } else { "hit" };
        let survived = if fight.died { 1.0 } else { SURVIVED };
        let marks = vec![
            self.way_in(),
            Mark::Spot {
                at: self.watch.eye(mate, t)?.at,
                state: "stood",
                player: Some(mate),
            },
            Mark::Spot {
                at: fight.first.spot,
                state: "enemy",
                player: Some(fight.opponent),
            },
        ];
        Some(Finding {
            kind: "let_them_past",
            topic: Topic::Angle,
            tone: Tone::Fix,
            player: mate,
            opponent: Some(fight.opponent),
            round: Some(fight.story.number),
            // It isn't this teammate's duel.
            duel: None,
            t,
            until: Some(fight.end),
            severity: severity * survived,
            title: "Let a flank through".into(),
            detail: format!("{text}. They {what} {victim} {after} later."),
            better: Some(better.into()),
            reasons: Vec::new(),
            numbers: vec![("before_hit_ms", (fight.hit - t) as f64)],
            marks,
        })
    }
}

fn ambush<'a, 'b>(
    watch: &'a Watch<'b>,
    utility: &'a Value,
    fight: &'a Fight<'a>,
) -> Ambush<'a, 'b> {
    let t = fight.first.seen;
    let from = (t - ROUTE_MS).max(fight.story.live + STEP_MS);
    Ambush {
        watch,
        utility,
        fight,
        t,
        route: back(from, t - 1).collect(),
    }
}

pub fn findings(watch: &Watch, utility: &Value, fights: &[Fight]) -> Vec<Finding> {
    let ambushes = fights.iter().filter(|fight| fight.snuck_up);
    let mut found: Vec<_> = ambushes
        .flat_map(|fight| ambush(watch, utility, fight).finding())
        .collect();
    // Letting one enemy past can cost two teammates. It's still one mistake.
    let mut told = BTreeSet::new();
    found.retain(|f| f.kind != "let_them_past" || told.insert((f.player, f.opponent, f.t)));
    found
}
