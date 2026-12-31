//! What a team knew about the enemies during a round, and whether that gave a flank away.
//!
//! Teammates share their minimap, so an enemy one of them had on screen is known to all. Nothing
//! here uses where an unseen enemy really was. The rules are in `docs/findings.md`.

use crate::{
    fights::{agent, other_fight, watches, Fight},
    finding::{Finding, Mark, Reason, Tone, Topic},
    ground::units,
    habits::alive_before,
    model::{position, Id, Point},
    noise::{Kind, STRETCHES, STRETCH_MS},
    story::{team, Story},
    traps::{traps, with_article, Watched},
    watch::{Watch, RECENT_MS},
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// How often sightings are looked for. A multiple of the 125 ms every upload keeps.
const STEP_MS: i64 = 500;
/// How long before the enemy came into view a warning would still have helped.
const WARNING_MS: i64 = 3000;
/// A sound still warns this shortly before. It says that someone is there now.
const SOUND_MS: i64 = 1000;
/// How far back sounds and traps are looked for.
const HEARD_MS: i64 = 10_000;
/// Enemies seen within this of each other are together, in units.
const TOGETHER: f64 = 2500.0;
/// With more enemies than this unseen, a missing one says nothing about where they are.
const FEW: usize = 2;
/// A finding about a fight the player survived counts for less.
const SURVIVED: f64 = 0.6;

/// When and where a team last had an enemy on screen.
#[derive(Clone, Copy)]
pub struct Sighting {
    pub t: i64,
    pub at: Point,
}

/// One team's knowledge at a moment: every living enemy, with the last sighting if there was one.
pub struct Known {
    pub t: i64,
    pub enemies: BTreeMap<Id, Option<Sighting>>,
}

impl Known {
    pub fn at(watch: &Watch, story: &Story, side: &str, t: i64) -> Self {
        let input = watch.input;
        let mut left: Vec<Id> = alive_before(story, t).into_iter().collect();
        left.retain(|&id| team(input, id) != side);
        let mut enemies: BTreeMap<Id, Option<Sighting>> =
            left.iter().map(|&id| (id, None)).collect();
        let grid = story.live.div_euclid(STEP_MS) + 1..=t.div_euclid(STEP_MS);
        for at in grid.rev().map(|i| i * STEP_MS) {
            if left.is_empty() {
                break;
            }
            let alive = alive_before(story, at);
            let mates: Vec<Id> = alive
                .iter()
                .copied()
                .filter(|&id| team(input, id) == side)
                .collect();
            left.retain(|&enemy| {
                let seen =
                    alive.contains(&enemy) && mates.iter().any(|&m| watches(watch, m, enemy, at));
                if seen {
                    let place = position(&input.tracks[&enemy], at);
                    enemies.insert(enemy, Some(Sighting { t: at, at: place }));
                }
                !seen
            });
        }
        Self { t, enemies }
    }

    /// Enemies seen recently enough to know roughly where they are.
    pub fn accounted(&self) -> Vec<(Id, Sighting)> {
        let recent = |(&id, seen): (&Id, &Option<Sighting>)| {
            let seen = (*seen)?;
            (self.t - seen.t <= RECENT_MS).then_some((id, seen))
        };
        self.enemies.iter().filter_map(recent).collect()
    }
}

/// "Iso", "Iso and Yoru", "Iso, Yoru and Miks".
fn list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// How long the player could hear one enemy running, in stretches when no other enemy could be
/// heard, so it wasn't one they already knew about.
fn heard(watch: &Watch, fight: &Fight, others: &[Id]) -> Option<i64> {
    let input = watch.input;
    let to = fight.first.seen - SOUND_MS;
    let from = (fight.first.seen - HEARD_MS).max(fight.story.live);
    let steps = |id: Id| -> BTreeSet<i64> {
        let sounds = input.noise.heard(input, id, fight.player, from, to);
        let steps = sounds.iter().filter(|s| s.kind != Kind::Ability);
        steps.map(|s| s.t.div_euclid(STRETCH_MS)).collect()
    };
    let mut theirs = steps(fight.opponent);
    for &id in others {
        let known = steps(id);
        theirs.retain(|stretch| !known.contains(stretch));
    }
    (theirs.len() >= STRETCHES).then_some(theirs.len() as i64 * STRETCH_MS)
}

/// Whether what the team knew pointed to the enemy who snuck up on the player.
fn warning(watch: &Watch, utility: &Value, fight: &Fight) -> Option<Finding> {
    let input = watch.input;
    let (story, me, enemy) = (fight.story, fight.player, fight.opponent);
    let t = (fight.first.seen - WARNING_MS).div_euclid(STEP_MS) * STEP_MS;
    if t <= story.live {
        return None;
    }
    let known = Known::at(watch, story, team(input, me), t);
    let seen = *known.enemies.get(&enemy)?;
    let who = agent(input, enemy);
    let name = |id: Id| agent(input, id);
    let here = position(input.tracks.get(&me)?, t);
    let metres = |at: Point| units(here, at) / 100.0;
    let ago = |seen: Sighting| (t - seen.t) as f64 / 1000.0;

    let accounted = known.accounted();
    let others: Vec<_> = accounted.iter().filter(|(id, _)| *id != enemy).collect();
    let missing = known.enemies.len() - accounted.len();
    let spotted = accounted.iter().any(|(id, _)| *id == enemy);
    let together = others.len() >= 2
        && others
            .iter()
            .all(|(_, a)| others.iter().all(|(_, b)| units(a.at, b.at) <= TOGETHER));
    let theirs = |text: String| Reason {
        player: Some(enemy),
        text,
    };

    let seen_at = fight.first.seen;
    let window = ((seen_at - HEARD_MS).max(story.live), seen_at - SOUND_MS);
    let set = traps(watch, utility, story, team(input, me), enemy, window);
    let alarm = set.iter().find_map(|trap| match trap.watched {
        Watched::WentOff(at) => Some((trap, at)),
        _ => None,
    });
    // Also those who have died since: they could be heard until then.
    let ids = input.players.by_id.keys().copied();
    let foes: Vec<_> = ids
        .filter(|&id| id != enemy && team(input, id) != team(input, me))
        .collect();
    // Nobody listens for footsteps in the middle of a fight.
    let heard = heard(watch, fight, &foes).filter(|_| other_fight(watch, fight).is_none());

    let mut reasons = Vec::new();
    let mut better = None;
    if let Some((trap, at)) = alarm {
        let ago = (seen_at - at) as f64 / 1000.0;
        reasons.push(Reason {
            player: Some(trap.owner),
            text: format!(
                "had {} go off {ago:.1} s before.",
                with_article(trap.ability)
            ),
        });
    }
    if let Some(ms) = heard {
        reasons.push(Reason {
            player: Some(me),
            text: format!("could hear {who} running for {:.1} s.", ms as f64 / 1000.0),
        });
    }
    let detail = if let Some((trap, _)) = alarm {
        better = Some("When a trap goes off, turn and hold that side.");
        format!("{} caught {who} on the way in.", trap.ability)
    } else if let Some(seen) = seen.filter(|_| spotted) {
        reasons.push(theirs(match ago(seen) {
            s if s < 1.0 => format!("was on your minimap, {:.0} m away.", metres(seen.at)),
            s => format!("was seen {s:.0} s before, {:.0} m away.", metres(seen.at)),
        }));
        better = Some("Check the minimap, and hold the side they were last seen on.");
        format!("Your team had already seen {who}.")
    } else if heard.is_some() {
        better = Some("When you hear footsteps, turn and hold that angle.");
        format!("You could hear {who} coming.")
    } else {
        reasons.push(theirs(match seen {
            Some(seen) => format!("hadn't been seen for {:.0} s.", ago(seen)),
            None => "hadn't been seen all round.".into(),
        }));
        if known.enemies.len() == 1 {
            better = Some("With one enemy left, hold the way they can get to you.");
            format!("{who} was the only enemy left.")
        } else if together {
            better = Some("When the rest are grouped up, expect the missing one on your flank.");
            match missing {
                1 => format!("{who} was the only one missing."),
                n => format!("{who} was one of {n} missing."),
            }
        } else if missing <= FEW && !others.is_empty() {
            better = Some("Keep count of who's missing, and hold the flank they could take.");
            match missing {
                1 => format!("{who} was the only one missing."),
                n => format!("{who} was one of {n} missing."),
            }
        } else {
            format!(
                "{missing} of {} enemies hadn't been seen lately.",
                known.enemies.len()
            )
        }
    };
    if together {
        let names: Vec<_> = others.iter().map(|(id, _)| name(*id)).collect();
        let near = others.iter().map(|(_, s)| metres(s.at));
        let near = near.fold(f64::INFINITY, f64::min);
        reasons.push(Reason {
            player: None,
            text: format!("{} were grouped up, {near:.0} m away.", list(&names)),
        });
    } else {
        reasons.extend(others.iter().map(|(id, seen)| Reason {
            player: Some(*id),
            text: format!("was seen {:.0} m away.", metres(seen.at)),
        }));
    }

    let mut marks: Vec<_> = accounted
        .iter()
        .map(|(id, seen)| Mark::Spot {
            at: seen.at,
            state: "seen",
            player: Some(*id),
        })
        .collect();
    marks.extend(alarm.map(|(trap, _)| Mark::Spot {
        at: trap.at,
        state: "trap",
        player: Some(trap.owner),
    }));
    let mut numbers = vec![
        ("enemies", known.enemies.len() as f64),
        ("missing", missing as f64),
    ];
    numbers.extend(seen.map(|s| ("last_seen_ms_ago", (t - s.t) as f64)));
    numbers.extend(heard.map(|ms| ("heard_ms", ms as f64)));
    let warned = better.is_some();
    Some(Finding {
        kind: if warned {
            "flank_signs"
        } else {
            "flank_no_signs"
        },
        topic: Topic::Choice,
        tone: if warned { Tone::Fix } else { Tone::Info },
        player: me,
        opponent: Some(enemy),
        round: Some(story.number),
        duel: fight.duel,
        t,
        until: Some(fight.end),
        severity: match (warned, fight.died) {
            (false, _) => 0.2,
            (true, true) => 0.6,
            (true, false) => 0.6 * SURVIVED,
        },
        title: if warned {
            "You could have read this flank"
        } else {
            "Hard flank to read"
        }
        .into(),
        detail,
        better: better.map(Into::into),
        reasons,
        numbers,
        marks,
    })
}

pub fn findings(watch: &Watch, utility: &Value, fights: &[Fight]) -> Vec<Finding> {
    let ambushes = fights.iter().filter(|fight| fight.snuck_up);
    ambushes
        .filter_map(|fight| warning(watch, utility, fight))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_read_as_a_list() {
        let names = ["Iso", "Yoru", "Miks"].map(String::from);
        assert_eq!(list(&names[..1]), "Iso");
        assert_eq!(list(&names[..2]), "Iso and Yoru");
        assert_eq!(list(&names), "Iso, Yoru and Miks");
    }
}
