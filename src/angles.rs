//! Findings about angles: which ones a player had not cleared when they were shot, and which a
//! teammate had cleared for them. The rules are in `docs/findings.md`.

use crate::{
    fights::{agent, off, Fight},
    finding::{line, lines, Finding, Mark, Tone, Topic},
    watch::{Look, Watch, FRESH_MS, HALF_VIEW_DEG},
};

/// How far back to look for an earlier check of the opponent's spot.
const MEMORY_MS: i64 = 20_000;
/// A finding about a fight the player survived counts for less.
const SURVIVED: f64 = 0.6;

fn seconds(ms: i64) -> String {
    let s = ms as f64 / 1000.0;
    if s < 1.0 {
        "under a second".into()
    } else {
        format!("{s:.0} s")
    }
}

/// What to say about a fight that opened outside the player's screen.
struct Lesson {
    kind: &'static str,
    title: &'static str,
    detail: String,
    better: String,
    weight: f64,
}

fn lesson(fight: &Fight, who: &str, own: Option<Look>, mate: Option<(Look, String)>) -> Lesson {
    let turned = format!("{:.0}° off your crosshair", fight.first.off);
    if let Some(look) = own.filter(|look| fight.first.seen - look.t <= FRESH_MS) {
        let ago = seconds(fight.first.seen - look.t);
        return Lesson {
            kind: "looked_away",
            title: "Looked away from the angle",
            detail: format!("You checked this {ago} earlier, then {who} came out {turned}."),
            better: "Hold the angle until you're behind cover.".into(),
            weight: 0.55,
        };
    }
    if let Some((look, name)) = mate.filter(|(look, _)| fight.first.seen - look.t <= FRESH_MS) {
        let ago = seconds(fight.first.seen - look.t);
        return Lesson {
            kind: "teammate_cleared",
            title: "Trusted a teammate's clear",
            detail: format!("{name} checked this {ago} earlier, but {who} was there, {turned}."),
            better: "Clear it yourself too. An enemy can move in seconds after a teammate checks."
                .into(),
            weight: 0.45,
        };
    }
    Lesson {
        kind: "uncleared_angle",
        title: "Swung an uncleared angle",
        detail: format!("{who} was {turned} when you swung."),
        better: "Pre-aim this corner before you peek.".into(),
        weight: 0.7,
    }
}

pub fn findings(watch: &mut Watch, fights: &[Fight]) -> Vec<Finding> {
    let mut found = Vec::new();
    // Enemies who came to the player are in `ambush`.
    for fight in fights.iter().filter(|fight| !fight.snuck_up) {
        if fight.first.off > HALF_VIEW_DEG {
            found.push(missed(watch, fight));
        } else if fight.died {
            found.extend(picture(watch, fight));
        }
    }
    found
}

fn missed(watch: &mut Watch, fight: &Fight) -> Finding {
    let input = watch.input;
    let (story, player, spot, t) = (
        fight.story,
        fight.player,
        fight.first.spot,
        fight.first.seen,
    );
    let own = watch.last_look(story, player, spot, t, MEMORY_MS);
    let mate = watch
        .mates(story, player, t)
        .into_iter()
        .filter_map(|id| watch.last_look(story, id, spot, t, MEMORY_MS))
        .max_by_key(|look| look.t);
    let named = mate.map(|look| (look, agent(input, look.by)));
    let who = agent(input, fight.opponent);
    let lesson = lesson(fight, &who, own, named);
    let head = input
        .stances
        .head(&input.tracks[&fight.opponent], fight.hit);
    let at_hit = watch.eye(player, fight.hit).and_then(|eye| off(eye, head));

    let mut marks = lines(fight.first.eye.at, &watch.angles(story, player, t), player);
    // The angle that mattered, last so it is drawn on top.
    let fresh = |look: &Look| t - look.t <= FRESH_MS;
    let checked = own.filter(fresh).or(mate.filter(fresh));
    marks.push(line(fight.first.eye.at, spot, checked, player));
    marks.push(Mark::Spot {
        at: spot,
        state: "enemy",
        player: Some(fight.opponent),
    });
    // Worse the further round it was, and if they were still turning when the first hit came.
    let far = (fight.first.off - HALF_VIEW_DEG) / (180.0 - HALF_VIEW_DEG);
    let late = if at_hit.is_some_and(|off| off > HALF_VIEW_DEG) {
        0.1
    } else {
        0.0
    };
    let survived = if fight.died { 1.0 } else { SURVIVED };
    let mut numbers = vec![
        ("off_deg", fight.first.off),
        ("seen_to_hit_ms", (fight.hit - t) as f64),
    ];
    numbers.extend(at_hit.map(|off| ("off_at_hit_deg", off)));
    numbers.extend(own.map(|look| ("own_check_ms_ago", (t - look.t) as f64)));
    numbers.extend(mate.map(|look| ("teammate_check_ms_ago", (t - look.t) as f64)));
    Finding {
        kind: lesson.kind,
        topic: Topic::Angle,
        tone: Tone::Fix,
        player,
        opponent: Some(fight.opponent),
        round: Some(story.number),
        duel: fight.duel,
        t,
        until: Some(fight.end),
        severity: (lesson.weight + 0.2 * far + late) * survived,
        title: lesson.title.into(),
        detail: lesson.detail,
        better: Some(lesson.better),
        reasons: Vec::new(),
        numbers,
        marks,
    }
}

/// Which angles were covered at a death the player saw coming. It isn't a mistake by itself.
fn picture(watch: &mut Watch, fight: &Fight) -> Option<Finding> {
    let input = watch.input;
    let angles = watch.angles(fight.story, fight.player, fight.first.seen);
    let count = |test: &dyn Fn(Option<Look>) -> bool| -> usize {
        angles.iter().filter(|a| test(a.checked)).count()
    };
    let missed = count(&|look| look.is_none());
    let mine = count(&|look| look.is_some_and(|l| l.by == fight.player));
    let shared = angles.len() - missed - mine;
    if missed + shared == 0 {
        return None;
    }
    let mut names: Vec<_> = angles
        .iter()
        .filter_map(|a| a.checked.filter(|l| l.by != fight.player))
        .map(|l| agent(input, l.by))
        .collect();
    names.sort();
    names.dedup();
    let mut parts = vec![format!("you cleared {mine}")];
    if shared > 0 {
        parts.push(format!("{} cleared {shared}", names.join(" and ")));
    }
    if missed > 0 {
        parts.push(format!("nobody cleared {missed}"));
    }
    let mut marks = lines(fight.first.eye.at, &angles, fight.player);
    marks.push(Mark::Spot {
        at: fight.first.spot,
        state: "enemy",
        player: Some(fight.opponent),
    });
    Some(Finding {
        kind: "open_angles",
        topic: Topic::Angle,
        tone: Tone::Info,
        player: fight.player,
        opponent: Some(fight.opponent),
        round: Some(fight.story.number),
        duel: fight.duel,
        t: fight.first.seen,
        until: Some(fight.end),
        severity: 0.05 * missed as f64,
        title: "Open angles".into(),
        detail: format!(
            "{} open {}: {}.",
            angles.len(),
            if angles.len() == 1 { "angle" } else { "angles" },
            parts.join(", ")
        ),
        better: None,
        reasons: Vec::new(),
        numbers: vec![
            ("angles", angles.len() as f64),
            ("checked", mine as f64),
            ("teammate", shared as f64),
            ("unchecked", missed as f64),
        ],
        marks,
    })
}
