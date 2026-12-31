//! Findings about choices: what a player should have done instead, or did well.
//! The rules are in `docs/findings.md`.

use crate::{
    fights::{agent, enemies, grid, off, watchers, watches, Fight, READY_DEG, STEP_IN_MS, STEP_MS},
    finding::{Finding, Mark, Tone, Topic},
    ground::{raised, units, HEAD},
    habits::{was_ahead, ALONE_M},
    model::{nearest, Id, Point},
    story::{duel_at, team, Kind, Moment, Story},
    watch::Watch,
};

/// How far to look for a better place to fight from, walking, in units.
const NEARBY: f64 = 500.0;
/// A better place is no more than this much closer to the killer, in units.
const CLOSER: f64 = 100.0;
/// Going back to an angle this soon, with both players this close to where they were.
const REPEEK_MS: i64 = 5000;
const SAME_PLACE: f64 = 400.0;
/// How long a teammate has to answer a death, and how long they need a view of the killer.
const SWING_MS: i64 = 3000;
const VIEW_MS: i64 = 500;
/// Running with a rifle, in units per second.
const RUN: f64 = 540.0;
/// A trade needs a teammate this close, in units. Waiting for one is worth it up to `WAIT_S`.
const TRADE_REACH: f64 = ALONE_M * 100.0;
const WAIT_S: f64 = 5.0;
/// At most this many findings of one good kind for one player.
const MAX_GOOD: usize = 3;

struct Advice {
    kind: &'static str,
    severity: f64,
    title: &'static str,
    detail: String,
    better: String,
    numbers: Vec<(&'static str, f64)>,
    marks: Vec<Mark>,
}

pub fn findings(watch: &Watch, stories: &[Story], fights: &[Fight]) -> Vec<Finding> {
    let mut found = Vec::new();
    for fight in fights.iter().filter(|f| f.died) {
        // One choice for one death: the first that applies is the one with the clearest answer.
        let advice = crossfire(watch, fight)
            .or_else(|| repeek(watch, fight))
            .or_else(|| gave_up_lead(watch, fight))
            .or_else(|| went_alone(watch, fight));
        found.extend(advice.map(|a| Finding {
            kind: a.kind,
            topic: Topic::Choice,
            tone: Tone::Fix,
            player: fight.player,
            opponent: Some(fight.opponent),
            round: Some(fight.story.number),
            duel: fight.duel,
            t: fight.first.seen,
            until: Some(fight.end),
            severity: a.severity,
            title: a.title.into(),
            detail: a.detail,
            better: Some(a.better),
            reasons: Vec::new(),
            numbers: a.numbers,
            marks: a.marks,
        }));
    }
    for story in stories {
        for (i, m) in story.moments.iter().enumerate() {
            if m.kind == Kind::Kill {
                found.extend(missed_trades(watch, story, m));
                found.extend(traded(watch, story, i));
            }
        }
    }
    let mut good: Vec<_> = fights.iter().filter_map(|f| ready(watch, f)).collect();
    found.append(&mut good);
    keep_best(found)
}

/// Keep each player's strongest few of every good kind. Mistakes are all kept.
fn keep_best(mut found: Vec<Finding>) -> Vec<Finding> {
    found.sort_by(|a, b| b.severity.total_cmp(&a.severity).then(a.t.cmp(&b.t)));
    let mut seen = std::collections::BTreeMap::new();
    found.retain(|f| {
        let n = seen.entry((f.player, f.kind)).or_insert(0);
        *n += 1;
        f.tone != Tone::Good || *n <= MAX_GOOD
    });
    found
}

fn head(watch: &Watch, id: Id, t: i64) -> Option<Point> {
    let track = watch.input.tracks.get(&id)?;
    nearest(track, t)?;
    Some(watch.input.stances.head(track, t))
}

fn spot(at: Point, state: &'static str, player: Id) -> Mark {
    Mark::Spot {
        at,
        state,
        player: Some(player),
    }
}

/// Two enemies watching the player at once.
fn crossfire(watch: &Watch, fight: &Fight) -> Option<Advice> {
    let input = watch.input;
    let (player, end) = (fight.player, fight.end);
    let others = watchers(watch, fight);
    let &(ms, second) = others.first()?;
    let heads: Vec<_> = others
        .iter()
        .filter_map(|&(_, id)| Some((id, head(watch, id, end)?)))
        .collect();
    let stood = head(watch, player, end)?;
    let killer = head(watch, fight.opponent, end)?;

    // The closest place that still faces the killer and none of the others, and isn't closer to
    // the killer.
    let walk = watch.ground.within(watch.place(player, end), NEARBY);
    let better = walk
        .iter()
        // The player's own place is too close to call a different one.
        .filter(|(_, &far)| far > 0.0)
        .map(|(&i, &far)| (far, raised(watch.ground.places[i].at, HEAD)))
        .filter(|(_, at)| {
            units(*at, killer) >= units(stood, killer) - CLOSER
                && watch.walls.clear(*at, killer)
                && heads.iter().all(|(_, h)| !watch.walls.clear(*at, *h))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0));
    let names = (agent(input, fight.opponent), agent(input, second));
    let mut marks = vec![
        spot(stood, "stood", player),
        spot(killer, "enemy", fight.opponent),
    ];
    marks.extend(heads.iter().map(|&(id, at)| spot(at, "enemy", id)));
    marks.extend(better.map(|(_, at)| spot(at, "better", player)));
    let advice = match better {
        Some((far, _)) => format!(
            "{:.0} m away, only {} could have seen you.",
            far / 100.0,
            names.0
        ),
        None => "Fall back to cover and isolate one of them.".into(),
    };
    let mut numbers = vec![
        ("enemies_watching", 1.0 + others.len() as f64),
        ("watched_ms", ms as f64),
    ];
    numbers.extend(better.map(|(far, _)| ("better_m", far / 100.0)));
    Some(Advice {
        kind: "crossfire",
        severity: if better.is_some() { 0.65 } else { 0.5 },
        title: "Caught in a crossfire",
        detail: format!("{} and {} could both shoot you here.", names.0, names.1),
        better: advice,
        numbers,
        marks,
    })
}

/// Going back to the same angle against someone who already knows about it.
fn repeek(watch: &Watch, fight: &Fight) -> Option<Advice> {
    let (player, opponent) = (fight.player, fight.opponent);
    if !fight.first.stepped {
        return None;
    }
    let from = fight.story.live.max(fight.first.seen - REPEEK_MS);
    // The last time the opponent had the player on screen before this fight.
    let before = grid(from, fight.first.seen - STEP_IN_MS)
        .filter(|&t| watches(watch, opponent, player, t) && watches(watch, player, opponent, t))
        .last()?;
    let (mine, now) = (head(watch, player, before)?, fight.first.eye.at);
    let theirs = head(watch, opponent, before)?;
    if units(mine, now) > SAME_PLACE || units(theirs, fight.first.spot) > SAME_PLACE {
        return None;
    }
    let lost: f64 = watch
        .input
        .damage
        .iter()
        .filter(|d| d.victim == player && d.t >= from && d.t < fight.first.seen)
        .map(|d| d.lost)
        .fold(0.0, |sum, lost| sum + lost);
    let who = agent(watch.input, opponent);
    let hurt = if lost > 0.0 {
        format!(", {lost:.0} damage down")
    } else {
        String::new()
    };
    let ago = (fight.first.seen - before) as f64 / 1000.0;
    Some(Advice {
        kind: "same_angle_again",
        severity: if lost > 0.0 { 0.7 } else { 0.55 },
        title: "Re-peeked the same angle",
        detail: format!("{who} had already seen you here {ago:.1} s earlier{hurt}."),
        better: "Re-peek from a different angle, or make them swing you.".into(),
        numbers: vec![
            ("seen_ms_ago", (fight.first.seen - before) as f64),
            ("damage_before", lost),
        ],
        marks: vec![
            spot(now, "stood", player),
            spot(fight.first.spot, "enemy", opponent),
        ],
    })
}

fn was_traded(fight: &Fight) -> bool {
    let death = |m: &&Moment| m.t == fight.end && m.victim == Some(fight.player);
    fight
        .story
        .moments
        .iter()
        .find(death)
        .is_some_and(|m| m.traded)
}

/// Stepping out to an enemy with more players alive and nothing forcing it. It costs the lead
/// unless a teammate trades it back. It ranks low: players who stepped out won these fights about
/// as often as players who held (docs/math-review.md).
fn gave_up_lead(watch: &Watch, fight: &Fight) -> Option<Advice> {
    let (input, story) = (watch.input, fight.story);
    if !fight.first.stepped
        || was_traded(fight)
        || !was_ahead(input, story, fight.player, fight.end)
    {
        return None;
    }
    let planted = |m: &Moment| m.kind == Kind::Plant && m.t <= fight.first.seen;
    let planted = story.moments.iter().any(planted);
    let attacking = story.sides.get(team(input, fight.player))? == "attack";
    // Attackers have to act until the spike is down, and defenders once it is.
    if attacking != planted {
        return None;
    }
    let ours = 1 + watch.mates(story, fight.player, fight.end).len();
    let theirs = enemies(watch, story, fight.player, fight.end).len();
    let who = agent(input, fight.opponent);
    let why = if planted { "post-plant" } else { "on defense" };
    Some(Advice {
        kind: "gave_up_lead",
        severity: (0.3 + 0.05 * (ours - theirs) as f64).min(0.45),
        title: "Peeked with the man advantage",
        detail: format!("It was {ours}v{theirs} {why}. You peeked {who}, and nobody traded you."),
        better: "You didn't need this duel. Let them come, with a teammate ready to trade.".into(),
        numbers: vec![("alive", ours as f64), ("enemies_alive", theirs as f64)],
        marks: vec![
            spot(fight.first.eye.at, "stood", fight.player),
            spot(fight.first.spot, "enemy", fight.opponent),
        ],
    })
}

/// Stepping out with no teammate close enough to trade.
fn went_alone(watch: &Watch, fight: &Fight) -> Option<Advice> {
    let (input, story) = (watch.input, fight.story);
    if !fight.first.stepped || was_traded(fight) {
        return None;
    }
    let walk = watch
        .ground
        .within(watch.place(fight.player, fight.first.seen), f64::INFINITY);
    let (far, mate) = watch
        .mates(story, fight.player, fight.first.seen)
        .into_iter()
        .filter_map(|id| Some((*walk.get(&watch.place(id, fight.first.seen)?)?, id)))
        .min_by(|a, b| a.0.total_cmp(&b.0))?;
    if far <= TRADE_REACH {
        return None;
    }
    let name = agent(input, mate);
    let wait = (far - TRADE_REACH / 2.0) / RUN;
    let better = if wait <= WAIT_S {
        format!("Wait about {wait:.0} s for {name}, then swing together.")
    } else {
        "Hold the angle instead. Nobody could get there in time to trade you.".into()
    };
    let mut marks = vec![
        spot(fight.first.eye.at, "stood", fight.player),
        spot(fight.first.spot, "enemy", fight.opponent),
    ];
    marks.extend(watch.place(mate, fight.first.seen).map(|place| {
        let way = watch.ground.way(&walk, place);
        Mark::Path {
            points: way.into_iter().map(|at| raised(at, HEAD)).collect(),
            state: "teammate",
            player: mate,
        }
    }));
    Some(Advice {
        kind: "went_alone",
        severity: if wait <= WAIT_S { 0.4 } else { 0.3 },
        title: "Peeked with nobody to trade",
        detail: format!(
            "{name} was closest, a {:.0} m walk away, and nobody traded you.",
            far / 100.0
        ),
        better,
        numbers: vec![("teammate_walk_m", far / 100.0), ("wait_s", wait)],
        marks,
    })
}

fn moment(kind: &'static str, tone: Tone, story: &Story, player: Id, t: i64) -> Finding {
    Finding {
        kind,
        topic: Topic::Choice,
        tone,
        player,
        opponent: None,
        round: Some(story.number),
        duel: None,
        t,
        until: None,
        severity: 0.5,
        title: String::new(),
        detail: String::new(),
        better: None,
        reasons: Vec::new(),
        numbers: Vec::new(),
        marks: Vec::new(),
    }
}

/// Teammates who could see the killer after a death that nobody avenged, and didn't shoot.
fn missed_trades(watch: &Watch, story: &Story, death: &Moment) -> Vec<Finding> {
    let input = watch.input;
    let (Some(killer), Some(victim)) = (death.player, death.victim) else {
        return Vec::new();
    };
    if death.traded {
        return Vec::new();
    }
    let dies = |id: Id| {
        let death = |m: &&Moment| m.t > death.t && m.is_death() && m.victim == Some(id);
        story.moments.iter().find(death).map_or(i64::MAX, |m| m.t)
    };
    let until = (death.t + SWING_MS).min(story.end).min(dies(killer));
    let Some(fell) = head(watch, victim, death.t) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for mate in watch.mates(story, victim, death.t) {
        let away = head(watch, mate, death.t).map(|at| units(at, fell));
        let Some(away) = away.filter(|&far| far <= TRADE_REACH) else {
            continue;
        };
        let fired = |s: &&crate::combat::Shot| {
            s.shooter == Some(mate) && s.t >= death.t - VIEW_MS && s.t <= until
        };
        if dies(mate) <= until || input.shots.iter().any(|s| fired(&s)) {
            continue;
        }
        let clear = |t: &i64| {
            let eye = watch.eye(mate, *t);
            let at = head(watch, killer, *t);
            eye.zip(at)
                .is_some_and(|(eye, at)| watch.walls.clear(eye.at, at))
        };
        let views: Vec<_> = grid(death.t, until).filter(clear).collect();
        let ms = views.len() as i64 * STEP_MS;
        let Some(&first) = views.first().filter(|_| ms >= VIEW_MS) else {
            continue;
        };
        let (Some(eye), Some(at)) = (watch.eye(mate, first), head(watch, killer, first)) else {
            continue;
        };
        let (dead, who) = (agent(input, victim), agent(input, killer));
        let far = away / 100.0;
        found.push(Finding {
            opponent: Some(killer),
            duel: duel_at(input, mate, killer, first),
            until: Some(until),
            severity: 0.6,
            title: "Missed the trade".into(),
            detail: format!(
                "{dead} died {far:.0} m from you. You had a clear shot at {who} and didn't take it."
            ),
            better: Some("When a teammate dies this close, go for the trade right away.".into()),
            reasons: Vec::new(),
            numbers: vec![
                ("in_view_ms", ms as f64),
                ("off_deg", off(eye, at).unwrap_or(0.0)),
                ("distance_m", units(eye.at, at) / 100.0),
            ],
            marks: vec![
                Mark::Line {
                    from: eye.at,
                    to: at,
                    state: "unchecked",
                    player: None,
                },
                spot(at, "enemy", killer),
            ],
            ..moment("missed_trade", Tone::Fix, story, mate, first)
        });
    }
    found
}

/// A kill that avenged a teammate.
fn traded(watch: &Watch, story: &Story, i: usize) -> Option<Finding> {
    let input = watch.input;
    let kill = &story.moments[i];
    let (player, enemy) = (kill.player?, kill.victim?);
    let avenged = &story.moments[kill.trades?];
    let mate = avenged.victim?;
    let took = (kill.t - avenged.t) as f64 / 1000.0;
    let mut marks = Vec::new();
    marks.extend(head(watch, player, kill.t).map(|at| spot(at, "stood", player)));
    marks.extend(head(watch, enemy, kill.t).map(|at| spot(at, "enemy", enemy)));
    Some(Finding {
        opponent: Some(enemy),
        duel: kill.duel,
        severity: 0.6 - 0.05 * took,
        title: "Got the trade".into(),
        detail: format!(
            "You killed {} {took:.1} s after {} fell.",
            agent(input, enemy),
            agent(input, mate)
        ),
        numbers: vec![("trade_s", took)],
        marks,
        ..moment("traded", Tone::Good, story, player, kill.t)
    })
}

/// A kill by someone whose crosshair was already on the angle.
fn ready(watch: &Watch, fight: &Fight) -> Option<Finding> {
    let winner = fight.won.as_ref().filter(|won| won.off <= READY_DEG)?;
    let input = watch.input;
    let (player, enemy) = (fight.opponent, fight.player);
    let who = agent(input, enemy);
    let (title, detail) = if winner.stepped {
        (
            "Pre-aimed the peek",
            format!("Your crosshair was on {who} as you swung."),
        )
    } else {
        (
            "Held the right angle",
            format!("Your crosshair was already where {who} came out."),
        )
    };
    Some(Finding {
        topic: Topic::Angle,
        opponent: Some(enemy),
        duel: fight.duel,
        until: Some(fight.end),
        severity: 0.5 - 0.05 * winner.off,
        title: title.into(),
        detail,
        numbers: vec![("off_deg", winner.off)],
        marks: vec![
            Mark::Line {
                from: winner.eye.at,
                to: winner.spot,
                state: "checked",
                player: None,
            },
            spot(winner.spot, "enemy", enemy),
        ],
        ..moment(
            "ready_on_angle",
            Tone::Good,
            fight.story,
            player,
            winner.seen,
        )
    })
}
