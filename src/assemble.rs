//! One film, start to finish: the container's frames and clock, who played,
//! their lives, the coordinates, and every reader's output, gathered into
//! the model.

use crate::actions;
use crate::analysis::{AccuracyData, AnalysisData, SpawnFactor, WeaponProfile};
use crate::calibrate::{apply_calibration, engine_to_world, level_matches, scale_paths_to_world, Pad, WORLD_PER_ENGINE};
use crate::components::{self, Params, SlotStates};
use crate::container::{Film as Container, Framing};
use crate::damage::{self, Cause};
use crate::events::{Body, Param, Value};
use crate::fire::{self, FilmFire};
use crate::game::{self, Grenade, Level};
use crate::grenades;
use crate::highlights::{extract_highlight_events, EventType, HighlightEvent};
use crate::hints::{Hints, SpawnKind};
use crate::holders::Holders;
use crate::inventory::{self};
use crate::levels::{self, LevelBox};
use crate::model::*;
use crate::motion::{extract_all_player_positions, small_lobby_deaths, ExtractionResult};
use crate::objectives;
use crate::payload::{for_each_event_view, walk_shared, Reader};
use crate::roster::{self, Roster};
use crate::types::*;
use crate::vitals::Vitals;
use crate::zones;
use crate::{StringId, TagId};
use std::collections::{BTreeMap, HashMap};

/// A player's latest sample may be this old and still place them at a deploy.
const DEPLOY_SAMPLE_FRAMES: i64 = 30;
/// The object comes down this close to its user, world units.
const DEPLOY_NEAR_WU: f64 = 30.0;
/// And the next nearest player this many times farther.
const DEPLOY_APART: f64 = 2.0;
/// Most world units between a thrower, at the frame their grenade appears,
/// and its first position (the grenade appears about 18 frames after the
/// throw event, already in flight).
const GRENADE_MATCH_WU: f64 = 15.0;
/// Flights are thinned to within this many world units of the full path.
const GRENADE_TOLERANCE: f64 = 0.25;
/// A flight ends at a gap of more frames than this between its updates, or
/// a step of more world units a frame than `GRENADE_STEP_WU`.
const GRENADE_GAP_FRAMES: i64 = 60;
const GRENADE_STEP_WU: f64 = 15.0;
/// Frames after a grenade flight's end in which a detonation naming its
/// object is still that grenade's.
const BLAST_AFTER_END_FRAMES: i64 = 60;
/// Ticks before an event in which the player's latest sample places an
/// event that carries no position.
const SAMPLE_TICKS: u32 = 120;
/// Without the parent state, a ride's exit comes this many frames after its
/// last sample at most.
const EXIT_SLACK: i64 = 90;
/// Two rides in the same seat at most this many ticks apart are one: the
/// game renews an attachment within a tick or two.
const RIDE_GAP_TICKS: i64 = 3;
/// Statborg slots of kills, deaths, suicides and spawns.
/// How far a HighlightEvents death and the kill it records can be apart: on
/// the test films within 6 ticks for all but five of 6,724, the latest 86.
const RECORDED_DEATH_TICKS: u32 = 90;
const KILLS_SLOT: u32 = 4;
const DEATHS_SLOT: u32 = 5;
const SUICIDES_SLOT: u32 = 8;
const SPAWNS_SLOT: u32 = 21;
/// Frames between a kill and the scoreboard counting the death.
const DEATH_FRAMES: i64 = 6;

/// A path's samples in world units, with each sample's state.
struct WorldPath {
    player: i32,
    positions: Vec<WorldPosition>,
    states: Vec<SampleState>,
}

/// A player's state at one sample, each value as of its last update.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct SampleState {
    yaw: Maybe,
    pitch: Maybe,
    z: Maybe,
    speed: Maybe,
    health: Maybe,
    shield: Maybe,
}

/// An `Option<f64>` in 8 bytes, not 16: a film holds one sample state per
/// player per tick. None is a NaN payload arithmetic never makes (it makes
/// only quiet NaNs, and none with these bits), so every f64, a NaN too,
/// comes back as it went in.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Maybe(u64);

impl Maybe {
    const NONE: u64 = 0x7ff4_e4f0_4e4f_4e45;

    fn get(self) -> Option<f64> {
        (self.0 != Maybe::NONE).then(|| f64::from_bits(self.0))
    }
}

impl Default for Maybe {
    fn default() -> Self {
        Maybe(Maybe::NONE)
    }
}

impl From<Option<f64>> for Maybe {
    fn from(v: Option<f64>) -> Self {
        Maybe(v.map_or(Maybe::NONE, f64::to_bits))
    }
}

/// A position code in box `bx` in world units: the play space's through the
/// calibration, another box's through the level's boxes. None for a box the
/// level doesn't list.
fn place(bx: u32, q: [u32; 3], w: [u32; 3], c: &Calibration, level: Option<&LevelBox>) -> Option<(f64, f64)> {
    if bx == level.map_or(0, |l| l.box_index) {
        return Some(window_to_world(q, w, c));
    }
    let v = level?.in_play_window(bx, q)?;
    let raw1 = v[0] * 2f64.powi(15 - w[0] as i32);
    let raw2 = v[1] * 2f64.powi(15 - w[1] as i32);
    Some((-c.scale_x * raw2 + c.offset_x, c.scale_y * raw1 + c.offset_y))
}

/// A mask of engine slots (bit 31 - id) as a mask of the player indices
/// that held them at `frame`.
fn players_mask(holders: &Holders, mask: u32, frame: i64) -> u32 {
    (0..32u32)
        .filter(|p| mask & (0x8000_0000 >> p) != 0)
        .map(|p| holders.api(p, frame))
        .filter(|&i| i < 32)
        .fold(0, |m, i| m | 0x8000_0000 >> i)
}

fn window_to_world(q: [u32; 3], w: [u32; 3], c: &Calibration) -> (f64, f64) {
    let raw1 = q[0] as f64 * 2f64.powi(15 - w[0] as i32);
    let raw2 = q[1] as f64 * 2f64.powi(15 - w[1] as i32);
    (-c.scale_x * raw2 + c.offset_x, c.scale_y * raw1 + c.offset_y)
}

/// The widths of the position fields (c1, c2, Z): the level's when the
/// catalogue has it (and, in a composite film, its widths match the detected
/// ones), else in a composite film c1 and c2 as detected and Z found by
/// `components::detect_z_width`.
pub(crate) fn position_widths(
    film: &Container,
    composite: bool,
    c2_start: i64,
    c2_width: Option<u32>,
    level: Option<&LevelBox>,
) -> Option<[u32; 3]> {
    if !composite {
        return level.map(|b| b.widths);
    }
    let c2w = c2_width?;
    if let Some(b) = level.filter(|b| level_matches(b, c2_start, c2_width)) {
        return Some(b.widths);
    }
    let c1 = (c2_start - levels::c1_at(level) as i64) as u32;
    components::detect_z_width(film, c1, c2w).map(|z| [c1, c2w, z])
}

/// The box the film's positions are quantized over: the hints' bounds, else
/// the catalogue's level the hints or the header name; and that level, when
/// the catalogue has it.
fn level_box(header: &crate::header::Header, hints: &Hints) -> (Option<LevelBox>, Option<&'static Level>) {
    let id = hints.level.map(|t| t.0).or(header.level);
    let catalogued = id.and_then(|i| game::level(TagId(i)));
    if let Some(b) = hints.level_bounds {
        let widths: [u32; 3] =
            std::array::from_fn(|k| (60.0 * (b.max[k] as f64 - b.min[k] as f64)).max(1.0).ceil().log2().ceil() as u32);
        let lb = LevelBox {
            min: b.min.map(|v| v as f64),
            max: b.max.map(|v| v as f64),
            widths,
            box_index: 0,
            box_bits: 1,
            others: Vec::new(),
        };
        return (Some(lb), catalogued);
    }
    let Some(id) = id else { return (None, None) };
    (levels::level(id).cloned(), catalogued)
}

/// Each path's sample states and jumps, from the component data of the
/// updates of the life each sample belongs to.
fn sample_states(
    film: &Container,
    paths: &[PlayerPath],
    params: &Params,
    level: Option<&LevelBox>,
    calib: &Calibration,
    vitals: &Vitals,
) -> (Vec<Vec<SampleState>>, Vec<Vec<i64>>) {
    let mut slot_states = SlotStates::read(film, params);
    let jumps = paths
        .iter()
        .map(|p| {
            let (Some(slots), Some(starts)) = (&p.life_slots, &p.life_starts) else { return Vec::new() };
            let mut out = Vec::new();
            for (k, &slot) in slots.iter().enumerate() {
                let (Some(&a), b) = (starts.get(k), starts.get(k + 1)) else { continue };
                let from = p.positions.get(a).map_or(i64::MIN, |m| m.frame);
                let to = b.and_then(|&b| p.positions.get(b)).map_or(i64::MAX, |m| m.frame);
                out.extend(slot_states.jumps(slot).iter().copied().filter(|&f| f >= from && f < to));
            }
            out
        })
        .collect();
    // Each slot's updates go once the last path that reads them is done.
    let mut last_reader: HashMap<i32, usize> = HashMap::new();
    for (k, p) in paths.iter().enumerate() {
        if let (Some(slots), Some(_)) = (&p.life_slots, &p.life_starts) {
            for &slot in slots {
                last_reader.insert(slot, k);
            }
        }
    }
    let mut states = Vec::with_capacity(paths.len());
    for (k, p) in paths.iter().enumerate() {
        let (Some(slots), Some(starts)) = (&p.life_slots, &p.life_starts) else {
            states.push(Vec::new());
            continue;
        };
        let mut life = 0;
        let of_path: Vec<SampleState> = p.positions
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    while life + 1 < starts.len() && starts[life + 1] <= i {
                        life += 1;
                    }
                    let s = slots.get(life).and_then(|&slot| slot_states.at(slot, m.frame)).unwrap_or_default();
                    let (health, shield) = slots.get(life).map_or((None, None), |&slot| {
                        let (h, s) = vitals.at(slot, m.frame);
                        (Some(h), s)
                    });
                    SampleState {
                        // Engine (cos, sin) to world (-sx sin, sy cos).
                        // A direction turns with the axes, not with the
                        // quantization's scales: world x is engine -y.
                        yaw: s
                            .aim
                            .map(|(y, _)| (calib.scale_y.signum() * y.cos()).atan2(-calib.scale_x.signum() * y.sin()))
                            .into(),
                        pitch: s.aim.map(|(_, p)| p).into(),
                        speed: s.speed.filter(|_| !m.in_vehicle).map(|v| v * WORLD_PER_ENGINE).into(),
                        // Seated, the rider's biped sends no position: its
                        // height would be the last one on foot.
                        z: level
                            .filter(|_| calib.source == CalibSource::LevelTable && !m.in_vehicle)
                            .and_then(|b| s.position.and_then(|(bx, q)| b.world_z(bx, q[2])))
                            .into(),
                        health: health.into(),
                        shield: shield.into(),
                    }
                })
                .collect();
        states.push(of_path);
        for &slot in slots {
            if last_reader.get(&slot) == Some(&k) {
                slot_states.forget(slot);
            }
        }
    }
    (states, jumps)
}

/// Ramer-Douglas-Peucker on (x, y): the samples that keep the polyline
/// within `tol` of the full one, first and last always kept.
fn thin(pts: &[(i64, f64, f64)], tol: f64) -> Vec<(i64, f64, f64)> {
    if pts.len() <= 2 {
        return pts.to_vec();
    }
    let mut keep = vec![false; pts.len()];
    keep[0] = true;
    keep[pts.len() - 1] = true;
    let mut stack = vec![(0, pts.len() - 1)];
    while let Some((a, b)) = stack.pop() {
        let (ax, ay, bx, by) = (pts[a].1, pts[a].2, pts[b].1, pts[b].2);
        let (dx, dy) = (bx - ax, by - ay);
        let len = dx.hypot(dy);
        let mut far = (0.0, 0);
        for (i, p) in pts.iter().enumerate().take(b).skip(a + 1) {
            let d =
                if len == 0.0 { (p.1 - ax).hypot(p.2 - ay) } else { ((p.1 - ax) * dy - (p.2 - ay) * dx).abs() / len };
            if d > far.0 {
                far = (d, i);
            }
        }
        if far.0 > tol {
            keep[far.1] = true;
            stack.push((a, far.1));
            stack.push((far.1, b));
        }
    }
    pts.iter().zip(keep).filter(|(_, k)| *k).map(|(p, _)| *p).collect()
}

/// A paired grenade flight, before conversion.
struct Flight {
    path_index: usize,
    grenade: Option<u32>,
    path: Vec<(i64, f64, f64)>,
    end: i64,
    deleted: bool,
    entity: (u32, u32),
    from: i64,
}

/// Each throw paired with the projectile created in the window after it
/// whose first position is nearest the thrower, each projectile used once.
fn pair_grenades(
    f: &grenades::Flights,
    paths: &[PlayerPath],
    world: &[WorldPath],
    w: [u32; 3],
    c: &Calibration,
    level: Option<&LevelBox>,
    frame_ticks: &[u32],
) -> Vec<Flight> {
    let owner: HashMap<i32, usize> =
        paths.iter().enumerate().flat_map(|(k, p)| p.life_slots.iter().flatten().map(move |&s| (s, k))).collect();
    let mut used = vec![false; f.projectiles.len()];
    let mut out = Vec::new();
    for t in &f.throws {
        let Some(&k) = t.slot_id.and_then(|s| owner.get(&s)) else { continue };
        let wp = &world[k];
        let at = |frame: i64| {
            let i = wp.positions.partition_point(|s| s.frame <= frame);
            i.checked_sub(1)
                .map(|i| &wp.positions[i])
                .filter(|s| fire::within_ticks(frame_ticks, s.frame, frame, SAMPLE_TICKS))
        };
        let best = f
            .projectiles
            .iter()
            .enumerate()
            .filter(|(j, p)| !used[*j] && p.from >= t.frame && p.from - t.frame <= grenades::WINDOW)
            .filter_map(|(j, p)| {
                let me = at(p.from)?;
                let &(_, bx, q) = p.path.first()?;
                let (x, y) = place(bx, q, w, c, level)?;
                Some((j, (x - me.x).hypot(y - me.y)))
            })
            .filter(|&(_, d)| d <= GRENADE_MATCH_WU)
            .min_by(|a, b| f64::total_cmp(&a.1, &b.1));
        let Some((j, _)) = best else { continue };
        used[j] = true;
        let p = &f.projectiles[j];
        let (path, end, deleted) = flight_path(p, w, c, level);
        out.push(Flight {
            path_index: k,
            grenade: t.grenade,
            path,
            end,
            deleted,
            entity: (p.entity, p.generation),
            from: p.from,
        });
    }
    out
}

/// A projectile's path in world units, thinned, with the frame it ended and
/// whether that is its deletion.
fn flight_path(
    p: &grenades::Projectile,
    w: [u32; 3],
    c: &Calibration,
    level: Option<&LevelBox>,
) -> (Vec<(i64, f64, f64)>, i64, bool) {
    let mut full: Vec<(i64, f64, f64)> = p
        .path
        .iter()
        .filter_map(|&(fr, bx, q)| {
            let (x, y) = place(bx, q, w, c, level)?;
            Some((fr, x, y))
        })
        .collect();
    // A missed deletion lets a later object in the same entity slot continue
    // the path: cut it at the first long gap or jump.
    let cut = full.windows(2).position(|s| {
        let gap = s[1].0 - s[0].0;
        gap > GRENADE_GAP_FRAMES || (s[1].1 - s[0].1).hypot(s[1].2 - s[0].2) > GRENADE_STEP_WU * gap as f64
    });
    let whole = cut.is_none();
    if let Some(i) = cut {
        full.truncate(i + 1);
    }
    let last = full.last().map(|s| s.0).unwrap_or(p.from);
    let deleted = whole && p.to.is_some_and(|to| to - last <= GRENADE_GAP_FRAMES);
    let end = if deleted { p.to.unwrap_or(last) } else { last };
    (thin(&full, GRENADE_TOLERANCE), end, deleted)
}

/// A bot's spawns when the scoreboard has no row of its: high enough that
/// nothing caps its lives (one fewer deaths, so its last life can survive).
const UNCOUNTED: f64 = 1e9;

/// What life assignment needs of each player, from the film: the roster, and
/// each player's deaths and spawns on the scoreboard. A player who leaves
/// has their row cleared, so a count is its highest value in each round
/// (the round the game sends with the row), summed over the rounds. A bot
/// that took a leaver's place can have no row at all; its lives are chained
/// by time without a count.
fn roster_entries(roster: &Roster, log: &crate::statlog::Log, hl_ticks: &[u32]) -> Vec<RosterEntry> {
    let at = |f: i64| usize::try_from(f).ok().and_then(|f| hl_ticks.get(f)).map_or(0.0, |&t| t as f64);
    let most = |id: usize, slot: u32| {
        let mut rounds: BTreeMap<u32, i32> = BTreeMap::new();
        for c in log.changes.iter().filter(|c| c.kind == 0 && c.id as usize == id && c.slot == slot) {
            let m = rounds.entry(c.round).or_insert(c.value);
            *m = (*m).max(c.value);
        }
        (!rounds.is_empty()).then(|| rounds.values().map(|&v| v as f64).sum())
    };
    let known = !log.changes.is_empty();
    // A death is the row's count for its round going up; a leaver's clear
    // takes it down, and the next death counts up from there. A rise by one
    // is a death at that frame, the rest of a bigger rise deaths since the
    // count's last change; the count can first be sent with deaths on it (a
    // bot's with two), which happened any time before in its round. A round
    // after the first begins with its first value on any row.
    let mut round_starts: HashMap<u32, i64> = HashMap::new();
    for c in log.changes.iter().filter(|c| c.round > 0) {
        let f = round_starts.entry(c.round).or_insert(c.frame);
        *f = (*f).min(c.frame);
    }
    let death_frames = |id: usize| {
        let mut out = Vec::new();
        // Per round, the count and the frame it changed at.
        let mut had: HashMap<u32, (i32, i64)> = HashMap::new();
        for c in log.changes.iter().filter(|c| c.kind == 0 && c.id as usize == id && c.slot == DEATHS_SLOT) {
            let prev = had.insert(c.round, (c.value, c.frame));
            let rise = (c.value - prev.map_or(0, |p| p.0)).max(0) as usize;
            let (earliest, at_frame) = match prev {
                Some((_, f)) => (f, usize::from(rise > 0)),
                None => (round_starts.get(&c.round).copied().unwrap_or(i64::MIN), 0),
            };
            out.extend(std::iter::repeat_n((earliest, c.frame), rise - at_frame));
            out.extend(std::iter::repeat_n((c.frame, c.frame), at_frame));
        }
        out
    };
    roster
        .players
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let has_row = log.changes.iter().any(|c| c.kind == 0 && c.id as usize == i);
            let uncounted = known && p.bot.is_some() && !has_row;
            RosterEntry {
                bot: p.bot.is_some(),
                last_team_id: p.team.map(|t| t as f64),
                xuid: p.xuid.map(|x| x.to_string()),
                present_at_beginning: Some(p.present_at_start),
                left_in_progress: Some(p.left.is_some()),
                deaths: if uncounted { Some(UNCOUNTED - 1.0) } else { most(i, DEATHS_SLOT).or(known.then_some(0.0)) },
                spawns: if uncounted { Some(UNCOUNTED) } else { most(i, SPAWNS_SLOT).or(known.then_some(0.0)) },
                listed: uncounted.then(|| (p.first.map_or(0.0, at), p.left.map_or(f64::INFINITY, at))),
                in_match: Some((
                    if p.present_at_start { f64::NEG_INFINITY } else { p.first.map_or(f64::NEG_INFINITY, at) },
                    p.left.map_or(f64::INFINITY, at),
                )),
                death_frames: known.then(|| death_frames(i)),
            }
        })
        .collect()
}

/// The film's game events (PlayerGameEventSmall), positions in world units
/// when the calibration is known.
fn game_events(film: &Container, p: &Params, c: Option<&Calibration>, holders: &Holders) -> Vec<(i64, GameEvent)> {
    let w = p.widths;
    let mut out = Vec::new();
    for_each_event_view(film, p, |frame, evs| {
        for e in evs {
            let Body::Game(g) = &e.body else { continue };
            let values = g
                .values
                .iter()
                .flatten()
                .map(|&(k, v)| {
                    let v = match v {
                        Value::Word(kind, value) => GameEventValue::Word { kind, value },
                        Value::Bit(b) => GameEventValue::Bit(b),
                        Value::Str(s) => GameEventValue::Text(s),
                        Value::Pos(p) => GameEventValue::Position(p.zip(c).map(|(q, c)| {
                            let (x, y) = window_to_world(q, w, c);
                            Position::new(x, y)
                        })),
                        Value::None => GameEventValue::Empty,
                    };
                    (StringId(k), v)
                })
                .collect();
            let players = players_mask(holders, g.last, frame as i64);
            let arguments = g
                .extra
                .iter()
                .flat_map(|x| x.1.iter().flatten())
                .map(|&a| match a {
                    Param::None => GameEventArgument::Empty,
                    Param::Player(p) => GameEventArgument::Player(
                        p.and_then(|p| u8::try_from(holders.api(p, frame as i64)).ok()).map(PlayerId),
                    ),
                    Param::Word(kind, value) => GameEventArgument::Word { kind, value },
                })
                .collect();
            let event = GameEvent {
                id: g.id,
                sequence: g.small,
                values,
                text: g.extra.map(|x| StringId(x.0)),
                arguments,
                players: PlayerMask(players),
            };
            out.push((frame as i64, event));
        }
    });
    out
}

/// The highlight tick of HighlightEvents time 0 from the medals, for films
/// whose kills don't fix it: the game sends a mode script's event to a
/// medal's recipient on the tick it awards the medal, so the offset between
/// a medal's time and the events naming its player peaks at the clock's
/// zero. `medals` are (player index, ms), `events` (frame, player mask);
/// `hl_ticks` is each frame's highlight tick. None unless one offset holds
/// at least 3 medals and half of them.
fn medal_clock(medals: &[(i32, f64)], events: &[(i64, u32)], hl_ticks: &[u32]) -> Option<f64> {
    const NEAR: f64 = 1.5;
    let mut votes: HashMap<i64, usize> = HashMap::new();
    let mut offsets: Vec<Vec<f64>> = Vec::with_capacity(medals.len());
    for &(player, ms) in medals {
        let bit = 0x8000_0000u32.checked_shr(player as u32).unwrap_or(0);
        let mut d: Vec<f64> = events
            .iter()
            .filter(|e| e.1 & bit != 0)
            .filter_map(|e| Some(*hl_ticks.get(usize::try_from(e.0).ok()?)? as f64 - ms * crate::lives::TICKS_PER_MS))
            .collect();
        let mut bins: Vec<i64> = d.iter().map(|x| x.round() as i64).collect();
        bins.sort_unstable();
        bins.dedup();
        for b in bins {
            *votes.entry(b).or_default() += 1;
        }
        d.sort_by(f64::total_cmp);
        offsets.push(d);
    }
    let (&peak, &n) = votes.iter().max_by_key(|&(&b, &n)| (n, std::cmp::Reverse(b)))?;
    if n < 3 || 2 * n < medals.len() {
        return None;
    }
    // Each medal's offset nearest the peak, and their median.
    let mut near: Vec<f64> = offsets
        .iter()
        .filter_map(|d| {
            d.iter()
                .copied()
                .filter(|x| (x - peak as f64).abs() <= NEAR)
                .min_by(|a, b| (a - peak as f64).abs().total_cmp(&(b - peak as f64).abs()))
        })
        .collect();
    near.sort_by(f64::total_cmp);
    near.get(near.len() / 2).copied()
}

/// Ticks between a kill and the headshot event sent with it.
const HEADSHOT_TICKS: u32 = 2;

/// The game ends a match by killing everyone still alive (cause World), and
/// the film runs on for this many ticks after: 6 s, on every one of the 76
/// test films that record those deaths (the scoreboard counts none of them).
const MATCH_END_TICKS: i64 = 362;
const MATCH_END_SLACK: i64 = 3;

/// Frames after a death that its kill event, or the fatal hit, can come.
const INFERRED_KILL_FRAMES: i64 = 60;

/// How recent a hit must be to make its attacker the killer, as the game
/// credits a kill: 6 s.
const KILL_CREDIT_TICKS: u32 = 360;

/// The share of a victim's shield and health a player must have taken to
/// assist in the kill.
const ASSIST_SHARE: f64 = 0.2;

/// Marks each kill the game counted as a headshot: the headshot event for
/// its killer nearest it within [`HEADSHOT_TICKS`], each event used once.
/// `events` are in tick order.
fn mark_headshots(events: &mut [TimedEvent]) {
    let shots: Vec<(Tick, PlayerId)> = events
        .iter()
        .filter_map(|e| match e.event {
            Event::Headshot(h) => Some((e.tick, h.player)),
            _ => None,
        })
        .collect();
    if shots.is_empty() {
        return;
    }
    let mut used = vec![false; shots.len()];
    for e in events.iter_mut() {
        let Event::Kill(k) = &mut e.event else { continue };
        let from = shots.partition_point(|s| s.0 .0 + HEADSHOT_TICKS < e.tick.0);
        let best = (from..shots.len())
            .take_while(|&i| shots[i].0 .0 <= e.tick.0 + HEADSHOT_TICKS)
            .filter(|&i| !used[i] && Some(shots[i].1) == k.killer)
            .min_by_key(|&i| shots[i].0 .0.abs_diff(e.tick.0));
        if let Some(i) = best {
            used[i] = true;
        }
        k.headshot = Some(best.is_some());
    }
}

/// The vehicle tracks: each tagged vehicle's position records, split where
/// its id stands for a new vehicle, by first frame then id. Records with no
/// known tag are chance matches of the scanner and are left out.
fn vehicle_tracks(ex: &ExtractionResult, c: &Calibration) -> Vec<(i32, u32, Vec<WorldPosition>, Option<i64>)> {
    let mut out = Vec::new();
    // Each track with the frame its vehicle left the map.
    let mut track = |id: i32, tag: u32, pts: &[MotionPoint]| {
        let gone = pts.last().and_then(|p| ex.vehicle_ident.removed(id, p.frame));
        out.push((id, tag, apply_calibration(pts, c), gone));
    };
    for (&id, v) in &ex.vehicles {
        let mut v = v.clone();
        v.sort_by_key(|s| s.gp);
        let starts = ex.vehicle_ident.starts(id);
        let mut cur: Option<(usize, u32, Vec<MotionPoint>)> = None;
        for s in &v {
            let k = starts.iter().rposition(|x| x.0 <= s.tick).unwrap_or(0);
            let Some(tag) = ex.vehicle_ident.tag(id, s.tick) else { continue };
            if let Some((_, t, pts)) = cur.take_if(|c| c.0 != k || c.1 != tag) {
                track(id, t, &pts);
            }
            let p = MotionPoint { frame: s.tick, raw1: s.c1, raw2: s.c2, gp: s.gp, in_vehicle: false, vehicle: id };
            cur.get_or_insert_with(|| (k, tag, Vec::new())).2.push(p);
        }
        if let Some((_, t, pts)) = cur {
            track(id, t, &pts);
        }
    }
    out.sort_by_key(|t| (t.2[0].frame, t.0));
    out
}

/// What the first walk's readers collect: the readers that need no paths.
#[derive(Default)]
struct FirstWalk {
    stat_log: crate::statlog::Log,
    vehicle_ident: crate::vehicles::Vehicles,
    vitals_marks: crate::vitals::Marks,
    inv: inventory::Inventory,
    inputs: crate::control::Inputs,
    splash_seen: crate::splash::Seen,
    thrown: grenades::Flights,
    deploys_seen: crate::deploys::Seen,
    attach_seen: crate::attach::Seen,
    controls: crate::owners::Controls,
    designators: crate::teams::Designators,
    recreated: crate::recreate::Recreated,
}

impl FirstWalk {
    fn read(film: &Container, p: Params, holders: &Holders, level: Option<&LevelBox>) -> FirstWalk {
        let mut w = FirstWalk::default();
        let actor_control = crate::registry::Schema::read(&film.chunks[0]).biped.actor_control;
        w.vitals_marks = Vitals::start(film, &p, level);
        w.recreated = walk_shared(
            film,
            p,
            &mut [
                &mut crate::statlog::reader(film, p, holders, &mut w.stat_log),
                &mut w.vehicle_ident.reader(),
                &mut Vitals::reader(&mut w.vitals_marks),
                &mut inventory::reader(&mut w.inv),
                &mut crate::control::reader(film, p, &mut w.inputs),
                &mut crate::splash::reader(film, &mut w.splash_seen),
                &mut grenades::reader(&mut w.thrown),
                &mut crate::deploys::reader(&mut w.deploys_seen),
                &mut crate::attach::reader(actor_control, &mut w.attach_seen),
                &mut crate::owners::reader(&mut w.controls),
                &mut crate::teams::reader(&mut w.designators),
            ],
        );
        w
    }
}

pub(crate) fn assemble(chunks: Vec<Vec<u8>>, has_highlights: bool, hints: &Hints) -> Result<crate::Film, crate::Error> {
    let film = Container::new(chunks, Framing::Packets);
    // Every tick of a film sends the tick message; replay chunks without one
    // aren't a film's.
    let ticks = film
        .frames()
        .any(|f| crate::payload::find_tick_message(f.chunk, 8 * f.start as i64, 8 * f.end as i64).is_some());
    if !ticks {
        return Err(crate::Error::NoTicks);
    }
    let packets = film.framing == Framing::Packets;
    let raw_header = crate::header::read(&film.chunks[0]);
    let highlights: Vec<HighlightEvent> =
        if has_highlights { extract_highlight_events(&film.chunks[film.chunks.len() - 1]) } else { Vec::new() };
    let mut roster = roster::read(&film, &highlights);
    let holders = Holders::new(&roster);
    let (level_owned, level_model) = level_box(&raw_header, hints);
    let level = level_owned.as_ref();
    let encoding_mode = crate::container::detect_encoding_mode(&film, Some(roster.players.len()));
    let composite = encoding_mode == EncodingMode::MultiplayerComposite;
    let with_level = |w: [u32; 3]| {
        let mut p = Params::new(w);
        p.set_level(level);
        p
    };
    // The position fields' layout comes from a scan of every update, which
    // takes about as long as the first walk. With the level's box in the
    // catalogue the walk needn't wait for it: the walk takes the box's
    // widths while the scan runs on another thread, and runs again in the
    // rare film whose fields don't fit the box. Without threads (wasm) the
    // two run one after the other.
    let guess = level.map(|b| b.widths).filter(|_| composite && packets);
    let (coords, early) = std::thread::scope(|s| {
        let scan = composite.then(|| {
            std::thread::Builder::new().spawn_scoped(s, || crate::replication::detect_coord_widths(&film)).ok()
        });
        let early = match &scan {
            Some(Some(_)) => guess.map(|w| (w, FirstWalk::read(&film, with_level(w), &holders, level))),
            _ => None,
        };
        let coords = scan.map(|h| match h {
            Some(h) => h.join().expect("the position layout scan panicked"),
            None => crate::replication::detect_coord_widths(&film),
        });
        (coords, early)
    });
    let layout = crate::motion::Layout { mode: encoding_mode, composite: coords };
    let (c2_start, c2w) = layout.composite.map_or((0, None), |(s, w)| (s as i64, Some(w)));
    let widths = position_widths(&film, composite, c2_start, c2w, level);
    let params = widths.map(with_level);
    // The readers that walk the tick packets by their grammar.
    let walk = params.filter(|_| composite && packets);
    if let Some(p) = params.filter(|_| packets) {
        roster.mark_present(&crate::statlog::players_at_start(&film, p));
    }

    // One walk for the readers that need no paths. The scoreboard gives
    // every player's deaths and spawns, which the paths need.
    let first = match (walk, early) {
        (Some(_), Some((w, first))) if Some(w) == widths => first,
        (Some(p), _) => FirstWalk::read(&film, p, &holders, level),
        (None, _) => FirstWalk::default(),
    };
    let FirstWalk {
        mut stat_log,
        mut vehicle_ident,
        vitals_marks,
        inv,
        inputs,
        splash_seen,
        thrown,
        deploys_seen,
        attach_seen,
        controls,
        designators,
        recreated,
    } = first;
    // The passes from here on number what they read by it.
    let recreated = film.recreated.get_or_init(|| recreated);
    let mut team_history: Vec<Vec<(i64, u32)>> = Vec::new();
    if let Some(p) = walk {
        crate::statlog::finish(&mut stat_log);
        vehicle_ident.finish(&film, p, recreated);
        // Teams for the players HighlightEvents doesn't give one: bots, and
        // people without records.
        let team_rows = stat_log.changes.iter().any(|c| c.kind == 1);
        let series = crate::teams::finish(&film, designators);
        crate::teams::assign(&mut roster, &series, team_rows);
        team_history = crate::teams::history(&roster, &series);
    }
    let vitals = walk.map(|_| Vitals::finish(vitals_marks, recreated));
    let splashes = walk.map(|_| crate::splash::finish(splash_seen)).unwrap_or_default();
    let deploys = walk.map(|_| crate::deploys::finish(deploys_seen)).unwrap_or_default();
    let attachments = walk.map(|_| crate::attach::finish(attach_seen));
    let mut entries = roster_entries(&roster, &stat_log, &film.highlight_ticks());
    let xuids: Vec<String> = roster.players.iter().map(|p| p.xuid.map(|x| x.to_string()).unwrap_or_default()).collect();
    let owners = crate::owners::owners(&controls, &holders);
    // A player spawned at least as often as the film names lives of theirs,
    // whatever the scoreboard counts (a joiner it never lists counts none).
    for (i, e) in entries.iter_mut().enumerate() {
        let named = owners.values().filter(|o| o.player as usize == i).count() as f64;
        if named > 0.0 && e.spawns.is_some_and(|s| s < named) {
            e.spawns = Some(named);
        }
    }
    let ex = extract_all_player_positions(
        &film,
        layout,
        Some(&entries),
        &highlights,
        &xuids,
        level,
        walk.map(|_| vehicle_ident),
        attachments,
        &owners,
        &crate::owners::nobodys(&controls),
    );
    let paths = &ex.paths;

    // Spawn pads from the hints anchor fitted coordinates.
    let pads: Vec<Pad> = hints.usable_pads().map(|(_, p)| Pad { x: p.position.x, y: p.position.y }).collect();
    let bounds = (!pads.is_empty()).then(|| {
        let (mut min_x, mut max_x, mut min_y, mut max_y) =
            (f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY);
        for p in &pads {
            (min_x, max_x, min_y, max_y) = (min_x.min(p.x), max_x.max(p.x), min_y.min(p.y), max_y.max(p.y));
        }
        MapBounds { min_x, max_x, min_y, max_y, width: max_x - min_x }
    });
    let asset = raw_header.map_asset_id.map(|g| Guid(g).to_string());
    let (world_positions, calib) = scale_paths_to_world(
        paths,
        &pads,
        bounds.as_ref(),
        composite,
        asset.as_deref(),
        Some(ex.coord_layout),
        level,
        ex.c2_width,
    );
    let exact = calib.as_ref().is_some_and(|c| c.source == CalibSource::LevelTable);

    let extra: Vec<u32> = inv.pickups.iter().map(|p| p.tag).chain(inv.ground.iter().map(|g| g.tag)).collect();
    let player_of = |id: u32, frame: i64| holders.api(id, frame);
    let fired: Option<FilmFire> = params.map(|p| fire::read_mapped(&film, (&p).into(), paths, &extra, player_of));
    let scripts = crate::scripts::script_names(&film.chunks[0]);
    let mode = GameMode::from_scripts(&scripts);

    // What zone modes read of their zones' objects, by the zones' entities.
    let team_of = |pi: i32| roster.players.get(pi as usize).and_then(|p| p.team).map(|t| t as i32);
    let zone_input = match (zones::mode(&scripts), walk, &calib) {
        (Some(m), Some(p), Some(_)) => {
            let evs = zones::read(&film, (&p).into(), m, |slot, frame| holders.api(slot as u32, frame) as i32, team_of);
            let places = zones::event_places(&evs);
            let crates = zones::crates(&film);
            let mut ids: Vec<u32> = places.keys().copied().collect();
            if m == zones::Mode::Koth {
                ids.extend(crates.iter().filter(|c| c.1 == zones::HILL_TAG).map(|c| c.0));
                ids.sort_unstable();
                ids.dedup();
            }
            Some((m, evs, places, ids))
        }
        _ => None,
    };

    // A second walk for the readers that need the paths.
    let mut acts_out = actions::FilmActions::default();
    let mut aim = crate::accuracy::Aim::default();
    let mut ammo_log = crate::ammo::Log::default();
    let mut hill_seen = zones::HillScore::default();
    let mut objects_seen = zones::ObjectsSeen::default();
    let koth = zone_input.as_ref().is_some_and(|z| z.0 == zones::Mode::Koth) && exact;
    // Each sample's states, on another thread while the walk runs (in turn
    // without threads).
    let states_of = || match (&walk, &calib, &vitals) {
        (Some(p), Some(c), Some(v)) => sample_states(&film, paths, p, level, c, v),
        _ => (vec![Vec::new(); paths.len()], vec![Vec::new(); paths.len()]),
    };
    let (states, jumps) = std::thread::scope(|s| {
        let job = std::thread::Builder::new().spawn_scoped(s, states_of).ok();
        if let Some(p) = walk {
            let mut a = actions::reader(paths, mode.is_pvp(), player_of, &mut acts_out);
            let mut b = crate::accuracy::reader(paths, player_of, &mut aim);
            let mut c = crate::ammo::reader(paths, &mut ammo_log);
            let mut d = koth.then(|| zones::hill_score_reader(team_of, &mut hill_seen));
            let mut e = zone_input.as_ref().filter(|_| exact).map(|z| zones::objects_reader(&z.3, &mut objects_seen));
            let mut readers: Vec<&mut Reader<'_>> = vec![&mut a, &mut b, &mut c];
            if let Some(d) = d.as_mut() {
                readers.push(d);
            }
            if let Some(e) = e.as_mut() {
                readers.push(e);
            }
            walk_shared(&film, p, &mut readers);
        }
        match job {
            Some(h) => h.join().expect("the sample states panicked"),
            None => states_of(),
        }
    });
    let acts = walk.map(|_| acts_out);
    let ammo = ammo_log.players(paths.len());
    drop(ammo_log);
    let world: Vec<WorldPath> = paths
        .iter()
        .zip(world_positions)
        .zip(states)
        .map(|((p, positions), states)| WorldPath { player: p.player_index, positions, states })
        .collect();

    // The highlight clock: the kill events fix it to the tick.
    let hl_ticks = film.highlight_ticks();
    let pi_of: HashMap<&str, i32> = roster
        .players
        .iter()
        .enumerate()
        .filter(|(_, p)| p.xuid.is_some())
        .map(|(i, _)| (xuids[i].as_str(), i as i32))
        .collect();
    let hl_zero_tick = match (&fired, ex.hl_zero_tick) {
        (Some(ff), Some(z)) => {
            let deaths: Vec<(i32, f64)> = highlights
                .iter()
                .filter(|h| h.event_type == EventType::Death)
                .filter_map(|h| Some((*pi_of.get(h.xuid.as_str())?, h.time_ms)))
                .collect();
            Some(fire::highlight_zero(ff, &hl_ticks, &deaths, z).unwrap_or(z))
        }
        (_, z) => z,
    };
    // The mode scripts' events, which also fix the highlight clock when the
    // kills don't.
    let script_events = match &walk {
        Some(p) => game_events(&film, p, calib.as_ref(), &holders),
        None => Vec::new(),
    };
    let hl_zero_tick = hl_zero_tick.or_else(|| {
        let medals: Vec<(i32, f64)> = highlights
            .iter()
            .filter(|h| h.event_type == EventType::Medal)
            .filter_map(|h| Some((*pi_of.get(h.xuid.as_str())?, h.time_ms)))
            .collect();
        let masks: Vec<(i64, u32)> = script_events.iter().map(|(f, g)| (*f, g.players.0)).collect();
        medal_clock(&medals, &masks, &hl_ticks)
    });
    let clock = Clock { frame_ticks: ex.frame_ticks.clone(), highlight_ticks: hl_ticks, highlight_zero: hl_zero_tick };
    let tick = |frame: i64| Tick(usize::try_from(frame).ok().and_then(|f| ex.frame_ticks.get(f)).copied().unwrap_or(0));
    let pid = |i: i32| u8::try_from(i).ok().map(PlayerId);
    let at_frame = |k: usize, frame: i64| -> Option<Position> {
        let wp = &world[k];
        let i = wp.positions.partition_point(|s| s.frame <= frame).checked_sub(1)?;
        let s = &wp.positions[i];
        (calib.is_some() && fire::within_ticks(&ex.frame_ticks, s.frame, frame, SAMPLE_TICKS)).then(|| Position {
            x: s.x,
            y: s.y,
            z: wp.states.get(i).and_then(|st| st.z.get()),
        })
    };
    let path_of = |player: i32| paths.iter().position(|p| p.player_index == player);

    let mut events: Vec<(i64, Event)> = Vec::new();
    let hit_damage = fired.as_ref().zip(vitals.as_ref()).map(|(ff, v)| crate::hit_damage::read(ff, v)).unwrap_or_default();

    // A death the scoreboard counts moves the victim's deaths within a few
    // frames of the kill, or, where the mode stops updating a player's row
    // (Elimination's bots after the first round), their team's.
    let death_frames: Vec<(u32, u32, i64)> = stat_log
        .changes
        .iter()
        .filter(|c| c.slot == DEATHS_SLOT)
        .map(|c| (c.kind, c.id, c.frame))
        .collect();
    // Or the killer's kills: a row the mode stops updating can be the
    // victim's.
    let kill_frames: Vec<(u32, i64)> = {
        let mut had: HashMap<(u32, u32), i32> = HashMap::new();
        stat_log
            .changes
            .iter()
            .filter(|c| c.kind == 0 && c.slot == KILLS_SLOT)
            .filter(|c| had.insert((c.id, c.round), c.value).unwrap_or(0) < c.value)
            .map(|c| (c.id, c.frame))
            .collect()
    };
    // The deaths HighlightEvents records, by player and tick. On the test
    // films every death the scoreboard counts has one, and the few a film's
    // scoreboard leaves out that have one are all in the match stats: a
    // record at a kill counts it.
    let recorded_deaths: Vec<(i32, Tick)> = highlights
        .iter()
        .filter(|h| h.event_type == EventType::Death)
        .filter_map(|h| Some((*pi_of.get(h.xuid.as_str())?, clock.highlight_tick(h.time_ms as u32)?)))
        .collect();
    let recorded = |victim: PlayerId, at: Tick| {
        recorded_deaths.iter().any(|&(p, t)| p == i32::from(victim.0) && t.0.abs_diff(at.0) <= RECORDED_DEATH_TICKS)
    };
    let on_scoreboard = |victim: PlayerId, killer: Option<PlayerId>, frame: i64| {
        let team = roster.players.get(victim.0 as usize).and_then(|p| p.team);
        let row = |kind: u32, id: u32| {
            death_frames.iter().any(|&(k, i, f)| k == kind && i == id && (f - frame).abs() <= DEATH_FRAMES)
        };
        let killed = killer.filter(|&k| k != victim).is_some_and(|k| {
            kill_frames.iter().any(|&(i, f)| i == k.0 as u32 && (f - frame).abs() <= DEATH_FRAMES)
        });
        row(0, victim.0 as u32) || team.is_some_and(|t| row(1, t)) || killed
    };
    let scored = |victim: PlayerId, killer: Option<PlayerId>, frame: i64| {
        (!stat_log.changes.is_empty())
            .then(|| on_scoreboard(victim, killer, frame) || recorded(victim, tick(frame)))
    };
    // What dealt a death at `frame` to the victim's path `vk`: the last hit's
    // cause, and its weapon, else the killer's (path `kk`) last shot.
    let cause_and_weapon = |ff: &fire::FilmFire, vk: Option<usize>, kk: Option<usize>, frame: i64| {
        let tag = vk.and_then(|k| fire::kill_cause(ff, k, &ex.frame_ticks, frame));
        let (cause, owner) = match tag {
            Some(t)
                if damage::grenade_blast(t) && kk.is_some_and(|c| fire::threw_before(ff, c, &ex.frame_ticks, frame)) =>
            {
                (Some(Cause::Grenade), None)
            }
            Some(t) => {
                let (c, o) = damage::cause(t);
                (Some(c), o)
            }
            None => (None, None),
        };
        let named = owner.and_then(|o| ff.named(o));
        let weapon = match cause {
            Some(Cause::Weapon | Cause::Unknown) | None if named.is_none() => {
                kk.and_then(|k| fire::shot_before(ff, k, &ex.frame_ticks, frame))
            }
            _ => named,
        };
        (cause, weapon.map(|w| TagId(ff.weapons[w].id)).or(owner.map(TagId)))
    };
    if let Some(ff) = &fired {
        // Kills, with the fatal hit's cause and weapon.
        for (&(frame, victim, killer), d) in ff.kills.iter().zip(&ff.kill_details) {
            // The event names engine slots; a joiner may hold another's.
            let held = |id: Option<u32>| id.map(|i| holders.api(i, frame));
            let (victim, killer, assistant) = (held(victim), held(killer), held(d.assistant));
            let Some(victim) = victim.and_then(|v| pid(v as i32)) else { continue };
            let vk = path_of(victim.0 as i32);
            let kk = killer.and_then(|c| path_of(c as i32));
            let (cause, weapon) = cause_and_weapon(ff, vk, kk, frame);
            let (killer, assistant) = (killer.and_then(|k| pid(k as i32)), assistant.and_then(|a| pid(a as i32)));
            // Without a scoreboard, the match's end is told by its deaths.
            let at_end = cause == Some(Cause::World)
                && (clock.end().0 as i64 - tick(frame).0 as i64 - MATCH_END_TICKS).abs() <= MATCH_END_SLACK;
            let kill = Kill {
                victim,
                killer,
                killer_damage_percent: killer.map(|_| d.killer_percent),
                assistant,
                assistant_damage_percent: assistant.map(|_| d.assistant_percent),
                suicide: d.suicide,
                headshot: None,
                scored: scored(victim, killer, frame).or(at_end.then_some(false)),
                cause,
                weapon,
                position: vk.and_then(|k| at_frame(k, frame)),
                inferred: false,
                betrayal: false,
            };
            events.push((frame, Event::Kill(kill)));
        }
        for (k, shots) in ff.shots.iter().enumerate() {
            let Some(player) = pid(paths[k].player_index) else { continue };
            for &(frame, w) in shots {
                events.push((frame, Event::Shot(Shot { player, weapon: TagId(ff.weapons[w].id) })));
            }
        }
        let hit_weapons = crate::weapon_stats::hit_weapons(ff, &ex.frame_ticks);
        for (i, &(frame, attacker, victim)) in ff.hits.iter().enumerate() {
            let Some(victim) = pid(paths[victim].player_index) else { continue };
            let dmg = hit_damage.get(i).copied().unwrap_or_default();
            let hit = Hit {
                attacker: attacker.and_then(|a| pid(paths[a].player_index)),
                victim,
                damage: ff.hit_details[i].1.map(TagId),
                weapon: hit_weapons.get(i).copied().flatten().map(|w| TagId(ff.weapons[w].id)),
                shield: dmg.shield,
                body: dmg.body,
                from_vitals: dmg.measured,
            };
            events.push((frame, Event::Hit(hit)));
        }
        for (k, throws) in ff.throws.iter().enumerate() {
            let Some(player) = pid(paths[k].player_index) else { continue };
            for &(frame, g) in throws {
                events.push((frame, Event::Throw(Throw { player, grenade: g.and_then(Grenade::from_type) })));
            }
        }
        for (k, exits) in ff.exits.iter().enumerate() {
            let Some(player) = pid(paths[k].player_index) else { continue };
            for &(frame, v, seat) in exits {
                events.push((frame, Event::VehicleExit(VehicleExit { player, vehicle: EntityId(v as u16), seat })));
            }
        }
        for &(frame, sound, mask) in &ff.voice {
            let recipients = PlayerMask(players_mask(&holders, mask, frame));
            events.push((frame, Event::VoiceLine(VoiceLine { sound: TagId(sound), recipients })));
        }
        for &(frame, k, sound, priority, line) in &ff.chatter {
            let speaker = usize::try_from(k).ok().and_then(|k| pid(paths[k].player_index));
            events.push((frame, Event::Chatter(Chatter { speaker, sound: TagId(sound), priority, line })));
        }
    }

    let slot_owner: HashMap<i32, usize> =
        paths.iter().enumerate().flat_map(|(k, p)| p.life_slots.iter().flatten().map(move |&s| (s, k))).collect();
    for p in &inv.pickups {
        let Some(player) = slot_owner.get(&p.slot_id).and_then(|&k| pid(paths[k].player_index)) else { continue };
        events.push((p.frame, Event::Pickup(Pickup { player, item: TagId(p.tag), slot: p.slot })));
    }

    if let Some(a) = &acts {
        for (k, list) in a.actions.iter().enumerate() {
            let Some(player) = pid(paths[k].player_index) else { continue };
            for &(frame, kind, arg) in list {
                let kind = match kind {
                    actions::RELOAD => ActionKind::Reload,
                    actions::MELEE => ActionKind::Melee { target: pid(arg) },
                    actions::ZOOM => ActionKind::Zoom { level: arg.max(0) as u32 },
                    actions::EMPTY_CLICK => ActionKind::EmptyClick,
                    actions::CAMO => ActionKind::Camo,
                    actions::THRUST => ActionKind::Thruster,
                    actions::GRAPPLE => ActionKind::Grapple,
                    actions::SPRINT => ActionKind::Sprint,
                    actions::WEAPON_SET => ActionKind::WeaponSwitch { slot: arg.max(0) as u32 },
                    _ => continue,
                };
                events.push((frame, Event::Action(Action { player, kind })));
            }
        }
        for &(frame, slot) in &a.headshots {
            let pi = holders.api(slot as u32, frame) as i32;
            if let Some(p) = pid(pi).filter(|_| paths.iter().any(|q| q.player_index == pi)) {
                events.push((frame, Event::Headshot(Headshot { player: p })));
            }
        }
    }
    for (k, list) in jumps.iter().enumerate() {
        let Some(player) = pid(paths[k].player_index) else { continue };
        for &frame in list {
            events.push((frame, Event::Action(Action { player, kind: ActionKind::Jump })));
        }
    }

    // What needs world units.
    let mut grenade_flights = Vec::new();
    let mut projectile_flights = Vec::new();
    let mut vehicle_shots: Vec<(usize, i32, i64)> = Vec::new();
    let mut ground = Vec::new();
    let mut zones_out = Vec::new();
    let mut hill_score = None;
    let mut vehicles = Vec::new();
    let mut rides: Vec<Ride> = Vec::new();
    if let (Some(c), Some(w)) = (&calib, widths) {
        let flights =
            walk.map(|_| pair_grenades(&thrown, paths, &world, w, c, level, &ex.frame_ticks)).unwrap_or_default();
        if let Some(a) = &acts {
            for &(frame, k, from, to) in &a.teleports {
                let Some(player) = pid(paths[k].player_index) else { continue };
                let (fx, fy) = window_to_world(from, w, c);
                let (tx, ty) = window_to_world(to, w, c);
                let t = Teleport { player, from: Position::new(fx, fy), to: Position::new(tx, ty) };
                events.push((frame, Event::Teleport(t)));
            }
            for &(frame, projectile, q) in &a.blasts {
                let grenade = projectile
                    .and_then(|e| {
                        flights
                            .iter()
                            .find(|g| g.entity == e && g.from <= frame && frame <= g.end + BLAST_AFTER_END_FRAMES)
                    })
                    .and_then(|g| g.grenade)
                    .and_then(Grenade::from_type);
                let (x, y) = window_to_world(q, w, c);
                events.push((frame, Event::Detonation(Detonation { position: Position::new(x, y), grenade })));
            }
        }
        for g in &inv.ground {
            let Some((x, y)) = place(g.at_box, g.at, w, c, level) else { continue };
            let to = g.to.map(tick);
            let motion = g
                .moves
                .iter()
                .filter_map(|m| {
                    let (x, y) = place(m.at_box, m.at, w, c, level)?;
                    let z = level.and_then(|b| b.world_z(m.at_box, m.at[2]));
                    let velocity = m.velocity.map(|v| {
                        // Engine (x, y, z) is world (-10 y, 10 x, 10 z).
                        let [ex, ey, ez] = v.direction.map_or([0.0; 3], components::direction);
                        [-10.0 * v.speed * ey, 10.0 * v.speed * ex, 10.0 * v.speed * ez]
                    });
                    let world = |[ex, ey, ez]: [f64; 3]| [-ey, ex, ez];
                    let turned = m.orientation.and_then(|o| Some([world(o.forward()?), world(o.up()?)]));
                    Some(Motion {
                        turned, tick: tick(m.frame), position: Position { x, y, z }, velocity })
                })
                .collect();
            ground.push(GroundWeapon {
                motion,
                tag: TagId(g.tag),
                position: Position::new(x, y),
                from: tick(g.from),
                removed: to,
                taken: g.taken,
            });
        }
        // Every other projectile that flew: the shooter its creation names,
        // by their life, else their engine slot; a vehicle's are its rider's,
        // found once the rides are.
        let paired: std::collections::HashSet<((u32, u32), i64)> = flights.iter().map(|g| (g.entity, g.from)).collect();
        let owner: HashMap<i32, usize> =
            paths.iter().enumerate().flat_map(|(k, p)| p.life_slots.iter().flatten().map(move |&s| (s, k))).collect();
        for p in thrown.projectiles.iter().filter(|p| p.path.len() >= 2) {
            if paired.contains(&((p.entity, p.generation), p.from)) {
                continue;
            }
            let (path, end, deleted) = flight_path(p, w, c, level);
            if path.len() < 2 {
                continue;
            }
            let by_life = p.shooter.1.and_then(|h| h.biped_slot()).and_then(|s| owner.get(&s)).map(|&k| paths[k].player_index);
            let by_slot = p.shooter.0.map(|i| holders.api(i, p.from) as i32).filter(|&i| paths.iter().any(|q| q.player_index == i));
            if let Some(v) = p.shooter.1.and_then(|h| h.vehicle_slot()).filter(|_| by_life.is_none()) {
                vehicle_shots.push((projectile_flights.len(), v, p.from));
            }
            projectile_flights.push(ProjectileFlight {
                player: by_life.or(by_slot).and_then(pid),
                projectile: TagId(p.tag),
                path: path.iter().map(|&(fr, x, y)| PathPoint::new(tick(fr), Position::new(x, y))).collect(),
                end: tick(end),
                deleted,
            });
        }
        for f in flights {
            let Some(player) = pid(paths[f.path_index].player_index) else { continue };
            grenade_flights.push(GrenadeFlight {
                player,
                grenade: f.grenade.and_then(Grenade::from_type),
                path: f.path.iter().map(|&(fr, x, y)| PathPoint::new(tick(fr), Position::new(x, y))).collect(),
                end: tick(f.end),
                deleted: f.deleted,
            });
        }
        // Flags, placed where the event says, else at the player's latest
        // sample in the two seconds before. The events name players by their
        // engine slots, as game events do.
        if let Some(p) = &walk {
            for mut o in objectives::read(&film, p.into(), mode == GameMode::CaptureTheFlag) {
                o.player = holders.api(o.player as u32, o.frame) as i32;
                let position = match o.at {
                    Some(q) => {
                        let (x, y) = window_to_world(q, w, c);
                        Some(Position::new(x, y))
                    }
                    None => path_of(o.player).and_then(|k| at_frame(k, o.frame)),
                };
                let kind = match o.kind {
                    objectives::GRAB => FlagEventKind::Grab,
                    objectives::STEAL => FlagEventKind::Steal,
                    objectives::CAPTURE => FlagEventKind::Capture,
                    objectives::RETURN => FlagEventKind::Return,
                    objectives::CARRIER_KILLED => FlagEventKind::CarrierKilled,
                    _ => FlagEventKind::CaptureAssist,
                };
                if let Some(player) = pid(o.player) {
                    events.push((o.frame, Event::Flag(FlagEvent { kind, player, position })));
                }
            }
        }
        // Power seeds, placed as flags are.
        if let Some(p) = walk.filter(|_| scripts.contains("btbstockpileevents.lua")) {
            for mut o in objectives::read_seeds(&film, (&p).into()) {
                o.player = holders.api(o.player as u32, o.frame) as i32;
                let position = match o.at {
                    Some(q) => {
                        let (x, y) = window_to_world(q, w, c);
                        Some(Position::new(x, y))
                    }
                    None => path_of(o.player).and_then(|k| at_frame(k, o.frame)),
                };
                let kind = match o.kind {
                    objectives::SEED_STEAL => SeedEventKind::Steal,
                    objectives::SEED_DEPOSIT => SeedEventKind::Deposit,
                    _ => SeedEventKind::CarrierKilled,
                };
                if let Some(player) = pid(o.player) {
                    events.push((o.frame, Event::Seed(SeedEvent { kind, player, position })));
                }
            }
        }
        // Equipment uses: the player nearest the object it put down.
        if walk.is_some() {
            for u in deploys {
                let Some((x, y)) = place(u.at_box, u.at, w, c, level) else { continue };
                let mut d: Vec<(f64, i32)> = world
                    .iter()
                    .filter_map(|wp| {
                        let k = wp.positions.partition_point(|s| s.frame <= u.frame);
                        let s = &wp.positions[k.checked_sub(1)?];
                        (u.frame - s.frame <= DEPLOY_SAMPLE_FRAMES).then(|| ((s.x - x).hypot(s.y - y), wp.player))
                    })
                    .collect();
                d.sort_by(|a, b| f64::total_cmp(&a.0, &b.0));
                let Some(&(near, who)) = d.first() else { continue };
                let next = d.get(1).map_or(f64::INFINITY, |n| n.0);
                let Some(player) = pid(who).filter(|_| near <= DEPLOY_NEAR_WU && next >= DEPLOY_APART * near) else {
                    continue;
                };
                let used = EquipmentUse {
                    player,
                    equipment: TagId(u.equipment),
                    object: TagId(u.object),
                    position: Position::new(x, y),
                };
                events.push((u.frame, Event::EquipmentUse(used)));
            }
        }
        // Zones, hills and the skull.
        if let (Some((m, evs, places, ids)), Some(p)) = (zone_input, walk) {
            let snap = if exact { zones::snapshot_places(&film, p, &ids) } else { BTreeMap::new() };
            if m == zones::Mode::Koth && exact {
                hill_score = zones::finish_hill_score(hill_seen).map(|h| HillScore {
                    points_to_win: h.to_win,
                    hills_to_win: h.hills,
                    points: h
                        .runs
                        .iter()
                        .filter_map(|&(f, t, n)| Some(HillPoints { tick: tick(f), team: TeamId(u8::try_from(t).ok()?), points: n }))
                        .collect(),
                });
            }
            let mut objects = if exact { zones::finish_objects(objects_seen) } else { BTreeMap::new() };
            // The players inside, limited to the roster: before the match a
            // mask can name every slot.
            let on_roster = paths.iter().fold(0u32, |m, p| m | (0x8000_0000u32 >> (p.player_index as u32 & 31)));
            let team = |t: i32| u8::try_from(t).ok().map(TeamId);
            for &id in &ids {
                let (x, y) = match (snap.get(&id), places.get(&id).copied().flatten()) {
                    (Some(a), _) => {
                        let [x, y, _] = engine_to_world(a.map(f64::from));
                        (x, y)
                    }
                    (None, Some(q)) => window_to_world(q, w, c),
                    (None, None) => continue,
                };
                let o = objects.remove(&id).unwrap_or_default();
                let mut states: Vec<ZoneState> = o
                    .states
                    .iter()
                    .map(|s| ZoneState {
                        tick: tick(s.frame),
                        owner: team(s.owner),
                        capturing: team(s.capturing),
                        progress: s.progress,
                        contested: s.contested,
                        inside: PlayerMask(players_mask(&holders, s.inside, s.frame) & on_roster),
                    })
                    .collect();
                states.dedup_by(|b, a| {
                    (a.owner, a.capturing, a.progress, a.contested, a.inside)
                        == (b.owner, b.capturing, b.progress, b.contested, b.inside)
                });
                zones_out.push(Zone { entity: id, position: Position::new(x, y), letter: o.letter, shape: o.shape, states });
            }
            for e in &evs {
                let kind = match e.kind {
                    zones::CAPTURE => ZoneEventKind::Capture,
                    zones::SECURE => ZoneEventKind::Secure,
                    zones::SCORE => ZoneEventKind::Score,
                    zones::HILL_APPEAR => ZoneEventKind::HillAppear,
                    zones::HILL_LIVE => ZoneEventKind::HillLive,
                    zones::HILL_CONTROLLED => ZoneEventKind::HillControlled,
                    zones::BOSS_WAVE => ZoneEventKind::BossWave,
                    zones::SET_START => ZoneEventKind::SetStart,
                    zones::SET_COMPLETE => ZoneEventKind::SetComplete,
                    zones::SKULL_GRAB => ZoneEventKind::SkullGrab,
                    zones::SKULL_SPAWN => ZoneEventKind::SkullSpawn,
                    zones::HILL_WON => ZoneEventKind::HillWon,
                    zones::CONTEST_START => ZoneEventKind::ContestStart,
                    zones::CONTEST_END => ZoneEventKind::ContestEnd,
                    zones::CONTROL_LOST => ZoneEventKind::ControlLost,
                    zones::NEUTRAL => ZoneEventKind::Neutral,
                    _ => ZoneEventKind::NearlyWon,
                };
                let zone = e.zone.and_then(|z| zones_out.iter().position(|q| q.entity == z));
                events
                    .push((e.frame, Event::Zone(ZoneEvent { kind, player: pid(e.player), team: team(e.team), zone: zone.map(ZoneIndex) })));
            }
        }
        // Vehicles and the rides in them: the runs of a path's samples
        // spliced from one vehicle. With the parent state read a run is cut
        // where the life changes seat or moves into a part, its seat is the
        // one the parent state names, and the run that ends its attachment
        // lasts as long as the attachment: a vehicle can stop sending its
        // position with the rider still seated. Otherwise the seat is that of
        // the exit that ends the run.
        let tracks = vehicle_tracks(&ex, c);
        for (k, wp) in world.iter().enumerate() {
            let Some(player) = pid(wp.player) else { continue };
            let mine: std::collections::HashSet<i32> = paths[k].life_slots.iter().flatten().copied().collect();
            let spans: Vec<&crate::attach::Span> =
                ex.attachments.bipeds.iter().filter(|s| mine.contains(&s.id)).collect();
            let span_at = |f: i64| spans.iter().position(|s| s.from <= f && f <= s.to);
            let pos = &wp.positions;
            let mut i = 0;
            while i < pos.len() {
                let v = pos[i].vehicle;
                if !pos[i].in_vehicle || v < 0 {
                    i += 1;
                    continue;
                }
                let at = span_at(pos[i].frame);
                let mut j = i;
                while j + 1 < pos.len()
                    && pos[j + 1].in_vehicle
                    && pos[j + 1].vehicle == v
                    && span_at(pos[j + 1].frame) == at
                {
                    j += 1;
                }
                let last_of_span = at.is_some() && (j + 1 == pos.len() || span_at(pos[j + 1].frame) != at);
                let to = match at {
                    Some(at) if last_of_span => spans[at].to.max(pos[j].frame),
                    _ => pos[j].frame,
                };
                let from = pos[i].frame;
                let track =
                    tracks.iter().position(|t| t.0 == v && t.2[0].frame <= from && from <= t.2[t.2.len() - 1].frame);
                let seat = match at {
                    Some(at) => spans[at].seat,
                    None => fired.as_ref().and_then(|ff| {
                        ff.exits[k]
                            .iter()
                            .rfind(|x| ex.vehicle_ident.resolve(x.1) == v && x.0 >= from && x.0 <= to + EXIT_SLACK)
                            .map(|x| x.2)
                    }),
                };
                // A seat of a part (a turret, a side gun): the part the life
                // hangs from isn't the vehicle that moves.
                let part = at
                    .map(|at| spans[at].vehicle)
                    .filter(|&direct| direct >= 0 && direct != v)
                    .and_then(|direct| ex.vehicle_ident.tag(direct, from))
                    .map(TagId);
                let ride = Ride { player, vehicle: track.map(VehicleIndex), seat, part, from: tick(from), to: tick(to) };
                // An attachment the game renews a tick or two later is the
                // same ride.
                match rides.last_mut() {
                    Some(r)
                        if (r.player, r.vehicle, r.seat, r.part) == (ride.player, ride.vehicle, ride.seat, ride.part)
                            && ride.from - r.to <= RIDE_GAP_TICKS =>
                    {
                        r.to = r.to.max(ride.to)
                    }
                    _ => rides.push(ride),
                }
                i = j + 1;
            }
        }
        rides.sort_by_key(|r| (r.from, r.player));
        vehicles = tracks
            .into_iter()
            .map(|(id, tag, pts, gone)| {
                // Engine axes to world axes, as a player's aim yaw turns:
                // world x is engine -y, world y engine x.
                let headings = ex
                    .vehicle_ident
                    .forwards(id, pts[0].frame, gone)
                    .iter()
                    .filter(|(_, f)| f[0] != 0.0 || f[1] != 0.0)
                    .map(|&(frame, f)| Heading {
                        tick: tick(frame),
                        yaw: (c.scale_y.signum() * f[0]).atan2(-c.scale_x.signum() * f[1]),
                    })
                    .collect();
                let health = ex
                    .vehicle_ident
                    .health(id, pts[0].frame, gone)
                    .iter()
                    .map(|&(frame, health)| VehicleHealth { tick: tick(frame), health })
                    .collect();
                VehicleTrack {
                    entity: EntityId(id as u16),
                    tag: TagId(tag),
                    track: pts.iter().map(|p| PathPoint::new(tick(p.frame), Position::new(p.x, p.y))).collect(),
                    removed: gone.map(tick),
                    headings,
                    health,
                }
            })
            .collect();
    }

    for s in &splashes {
        let arguments = s
            .params
            .iter()
            .zip(&s.values)
            .map(|(&p, v)| match (u32::try_from(p), v) {
                (Ok(p), _) => pid(holders.api(p, s.frame) as i32).map(HudArgument::Player),
                (Err(_), Some(crate::splash::Arg::Number(n))) => Some(HudArgument::Number(*n)),
                (Err(_), Some(crate::splash::Arg::Key(k))) => Some(HudArgument::Text(StringId(*k))),
                (Err(_), None) => None,
            })
            .collect();
        events.push((s.frame, Event::HudMessage(HudMessage { key: StringId(s.key), arguments, viewers: s.seen_by })));
    }
    for (frame, g) in script_events {
        events.push((frame, Event::GameEvent(g)));
    }
    for r in &stat_log.respawns {
        if let Some(player) = pid(r.player as i32) {
            events.push((r.frame, Event::RespawnCountdown(RespawnCountdown { player, seconds: r.seconds })));
        }
    }

    // The HighlightEvents records, and their medals into the stream.
    let mut highlights_out = Vec::new();
    for h in &highlights {
        let player = pi_of.get(h.xuid.as_str()).and_then(|&i| pid(i));
        let t = clock.highlight_tick(h.time_ms as u32);
        let kind = match h.event_type {
            EventType::Kill => HighlightKind::Kill,
            EventType::Death => HighlightKind::Death,
            EventType::Medal => HighlightKind::Medal(h.medal_value),
            EventType::Mode => HighlightKind::Mode,
        };
        if let (HighlightKind::Medal(index), Some(player), Some(t)) = (kind, player, t) {
            let frame = clock.frame_at(t).unwrap_or(0) as i64;
            events.push((frame, Event::Medal(MedalAward { player, index })));
        }
        let xuid = Xuid(h.xuid.parse().unwrap_or(0));
        highlights_out.push(Highlight {
            player,
            xuid,
            gamertag: h.gamertag.clone(),
            kind,
            time_ms: h.time_ms as u32,
            tick: t,
        });
    }

    let deaths = match &ex.deaths {
        Some(d) => d.clone(),
        None => small_lobby_deaths(&film, roster.players.len(), Some(&entries), level),
    };
    // The game sends no kill event for a bot's death: it sends one only for
    // a victim with a player, and a bot has none. Such a death is still a
    // kill, at the frame its player let go of the life (else its last
    // sample).
    //
    // Who killed is the game's decision, and the scoreboard records it: a kill
    // counted then for the killer (once per count, the rows being per round; a
    // kill event spends its own), else a suicide counted for the victim.
    // Without either (the match over, no scoreboard) the game's own rule
    // decides from the film's hits: the fatal hit's attacker when an enemy,
    // else the most recent enemy to hit the victim in the 6 s before, else the
    // most recent player to (a teammate's hit is a betrayal, as the match
    // stats count it). The film can miss the fatal hit, so the scoreboard
    // comes first. The assists are the other enemies whose
    // hits on the life in the 6 s before add up to a fifth of its shield and
    // health; the largest is the assistant. (The game's test has no time limit,
    // but its damage records go: counting older hits names assists the
    // scoreboard never counts.)
    let rises = |slot: u32| {
        let mut out: Vec<(u32, i64)> = Vec::new();
        let mut had: HashMap<(u32, u32), i32> = HashMap::new();
        for c in stat_log.changes.iter().filter(|c| c.kind == 0 && c.slot == slot) {
            let prev = had.insert((c.id, c.round), c.value).unwrap_or(0);
            if c.value > prev {
                out.extend(std::iter::repeat_n((c.id, c.frame), (c.value - prev) as usize));
            }
        }
        out
    };
    let (kill_counts, suicide_counts) = (rises(KILLS_SLOT), rises(SUICIDES_SLOT));
    let near = |frame: i64, f: i64| (f - frame).abs() <= DEATH_FRAMES;
    let mut spent = vec![false; kill_counts.len()];
    for (frame, e) in &events {
        let Event::Kill(k) = e else { continue };
        let Some(killer) = k.killer.filter(|&c| c != k.victim) else { continue };
        let at = (0..kill_counts.len())
            .filter(|&i| !spent[i] && kill_counts[i].0 == killer.0 as u32 && near(*frame, kill_counts[i].1))
            .min_by_key(|&i| (kill_counts[i].1 - frame).abs());
        if let Some(i) = at {
            spent[i] = true;
        }
    }
    let has_teams = roster.players.iter().any(|p| p.team.is_some());
    // Teams just before the death: Infection moves its victim at the kill.
    let team_then = |p: PlayerId, frame: i64| {
        team_history
            .get(p.0 as usize)
            .and_then(|h| crate::teams::at(h, frame - 1))
            .or(roster.players.get(p.0 as usize).and_then(|r| r.team))
    };
    // A player without a team (a free for all's bot) is everyone's enemy.
    let enemies = |a: PlayerId, b: PlayerId, frame: i64| {
        a != b && (!has_teams || team_then(a, frame).is_none_or(|t| team_then(b, frame) != Some(t)))
    };
    let (body_max, shield_max) = crate::damage::spartan();
    let vitality = body_max + if vitals.as_ref().is_some_and(|v| v.shieldless()) { 0.0 } else { shield_max };
    if let Some(ff) = &fired {
        let recorded: Vec<(i64, PlayerId)> = events
            .iter()
            .filter_map(|(f, e)| match e {
                Event::Kill(k) => Some((*f, k.victim)),
                _ => None,
            })
            .collect();
        // (victim, its path, frame, the game's rule's killer, each enemy's
        // share of the life's shield and health)
        let mut unrecorded: Vec<(PlayerId, usize, i64, Option<PlayerId>, Vec<(PlayerId, f64)>)> = Vec::new();
        for (vk, p) in paths.iter().enumerate() {
            let Some(victim) = pid(p.player_index) else { continue };
            let starts = p.life_starts.clone().unwrap_or_else(|| vec![0]);
            for (j, &a) in starts.iter().enumerate() {
                let b = starts.get(j + 1).copied().unwrap_or(p.positions.len()).min(p.positions.len());
                let Some(slot) = p.life_slots.as_ref().and_then(|s| s.get(j)).copied() else { continue };
                if a >= b || !deaths.iter().any(|d| d.slot_id == slot) {
                    continue;
                }
                let (first, last) = (p.positions[a].frame, p.positions[b - 1].frame);
                let frame = owners.get(&slot).filter(|o| o.released).and_then(|o| o.end).unwrap_or(last);
                if recorded.iter().any(|&(f, v)| v == victim && f >= first && f <= frame + INFERRED_KILL_FRAMES) {
                    continue;
                }
                let by = |i: usize| ff.hits[i].1.and_then(|k| pid(paths[k].player_index));
                let on_life = |i: usize| ff.hits[i].2 == vk && ff.hits[i].0 <= frame + INFERRED_KILL_FRAMES;
                let recent: Vec<usize> = (0..ff.hits.len())
                    .rev()
                    .filter(|&i| on_life(i))
                    .take_while(|&i| {
                        fire::within_ticks(&ex.frame_ticks, ff.hits[i].0, frame.max(ff.hits[i].0), KILL_CREDIT_TICKS)
                    })
                    .collect();
                let killer = match recent.first().and_then(|&i| by(i)) {
                    Some(a) if enemies(a, victim, frame) => Some(a),
                    _ => recent
                        .iter()
                        .filter_map(|&i| by(i))
                        .find(|&a| enemies(a, victim, frame))
                        .or_else(|| recent.iter().find_map(|&i| by(i))),
                };
                let mut dealt: Vec<(PlayerId, f64)> = Vec::new();
                for i in recent.iter().copied().filter(|&i| ff.hit_details[i].0 == slot) {
                    let Some(a) = by(i).filter(|&a| enemies(a, victim, frame)) else { continue };
                    let d = hit_damage.get(i).map_or(0.0, |h| h.shield + h.body) / vitality;
                    match dealt.iter_mut().find(|x| x.0 == a) {
                        Some(x) => x.1 += d,
                        None => dealt.push((a, d)),
                    }
                }
                unrecorded.push((victim, vk, frame, killer, dealt));
            }
        }
        // Deaths and counted kills pair up nearest first over all of them, so
        // a chain of kills frames apart (Infection's) pairs each death with
        // its own; at equal distance the rule's killer goes first.
        let mut pairs: Vec<(i64, bool, usize, usize)> = Vec::new();
        for (d, &(victim, _, frame, rule, _)) in unrecorded.iter().enumerate() {
            for (i, &(id, f)) in kill_counts.iter().enumerate() {
                // A counted kill is of an enemy: betrayals count apart.
                let enemy = pid(id as i32).is_some_and(|k| enemies(k, victim, frame));
                if !spent[i] && enemy && near(frame, f) {
                    pairs.push(((f - frame).abs(), pid(id as i32) != rule, d, i));
                }
            }
        }
        pairs.sort_unstable();
        let mut credited: Vec<Option<PlayerId>> = vec![None; unrecorded.len()];
        for (_, _, d, i) in pairs {
            if credited[d].is_none() && !spent[i] {
                spent[i] = true;
                credited[d] = pid(kill_counts[i].0 as i32);
            }
        }
        for (&(victim, vk, frame, rule, ref dealt), credited) in unrecorded.iter().zip(credited) {
            let suicide = suicide_counts.iter().any(|&(id, f)| id == victim.0 as u32 && near(frame, f));
            let killer = credited.or(suicide.then_some(victim)).or(rule);
            let assist = dealt
                .iter()
                .copied()
                .filter(|&(a, share)| Some(a) != killer && share >= ASSIST_SHARE)
                .max_by(|a, b| a.1.total_cmp(&b.1));
            let kk = killer.and_then(|k| path_of(k.0 as i32));
            let (cause, weapon) = cause_and_weapon(ff, Some(vk), kk, frame);
            let kill = Kill {
                victim,
                killer,
                killer_damage_percent: None,
                assistant: assist.map(|a| a.0),
                assistant_damage_percent: assist.map(|a| (a.1 * 100.0) as u32),
                suicide: killer == Some(victim),
                headshot: None,
                scored: scored(victim, killer, frame),
                cause,
                weapon,
                position: at_frame(vk, frame),
                inferred: true,
                betrayal: false,
            };
            events.push((frame, Event::Kill(kill)));
        }
    }

    events.sort_by_key(|e| e.0);
    let mut events: Vec<TimedEvent> =
        events.into_iter().map(|(f, event)| TimedEvent { tick: tick(f), event }).collect();
    mark_headshots(&mut events);

    // Lives: each path split at its life starts, then the unowned ones.
    let coordinates = calib.as_ref().map(|c| Coordinates {
        source: match c.source {
            CalibSource::LevelTable => CoordinateSource::LevelBox,
            CalibSource::ForgeCanvas => CoordinateSource::ForgeCanvas,
            CalibSource::AssetTable => CoordinateSource::KnownLayout,
            CalibSource::SpawnFit => CoordinateSource::SpawnFit,
            CalibSource::ExtentFit => CoordinateSource::ExtentFit,
            CalibSource::TwoSpawn => CoordinateSource::TwoSpawn,
            CalibSource::SingleSpawn => CoordinateSource::SingleSpawn,
        },
        scale_x: c.scale_x,
        scale_y: c.scale_y,
        offset_x: c.offset_x,
        offset_y: c.offset_y,
        spawn_fit: c.spawn_samples.zip(c.spawn_inliers).map(|(checked, on_pads)| SpawnFit { checked, on_pads }),
    });
    let sample = |p: &MotionPoint, wpos: Option<&WorldPosition>, st: Option<&SampleState>| Sample {
        tick: tick(p.frame),
        raw: [p.raw1, p.raw2],
        position: wpos.map(|w| Position { x: w.x, y: w.y, z: st.and_then(|s| s.z.get()) }),
        yaw: st.and_then(|s| s.yaw.get()),
        pitch: st.and_then(|s| s.pitch.get()),
        speed: st.and_then(|s| s.speed.get()),
        health: st.and_then(|s| s.health.get()),
        shield: st.and_then(|s| s.shield.get()),
        in_vehicle: p.in_vehicle,
        vehicle: u16::try_from(p.vehicle).ok().map(EntityId),
    };
    // Before the lives: the spawn factors read the world positions, which go
    // as the lives are built.
    let spawn_factors = if composite && calib.is_some() && hints.usable_pads().next().is_some() {
        let pads: Vec<crate::spawns::Pad> = hints
            .usable_pads()
            .map(|(index, p)| crate::spawns::Pad {
                index,
                x: p.position.x,
                y: p.position.y,
                z: p.position.z,
                respawn: p.kind == SpawnKind::Respawn,
                team: p.team.map(|t| t.0 as i64),
            })
            .collect();
        let tracks: Vec<crate::spawns::WorldTrack<'_>> = world
            .iter()
            .map(|w| crate::spawns::WorldTrack { positions: &w.positions, z: w.states.iter().map(|s| s.z.get()).collect() })
            .collect();
        crate::spawns::explain(&pads, paths, &tracks, &ex.frame_ticks)
            .into_iter()
            .filter_map(|s| {
                Some(SpawnFactor {
                    tick: tick(s.frame),
                    player: pid(s.player)?,
                    pad: s.pad,
                    score: s.score,
                    better: s.better,
                    same: s.same,
                    worse: s.worse,
                    sources: s.counts,
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    // The film is read for the last time here, so its chunks go before the
    // lives, the largest part of the model, are built.
    let engine_read = match &level {
        Some(lv) if exact && packets => Some(crate::gamestate::read(&film, lv.widths, lv.box_bits, &holders)),
        _ => None,
    };
    let world_read = match params {
        Some(p) if exact && packets => Some(crate::world::read(&film, p)),
        _ => None,
    };
    let variant_read = crate::variant::read(&film.chunks[0]);
    let stat_settings_read = crate::variant_stats::read(&film.chunks[0]);
    #[cfg(not(feature = "raw"))]
    drop(film);
    let mut lives = Vec::new();
    // Each path's world positions and states go as its lives are built.
    for (p, wp) in paths.iter().zip(world) {
        let starts = p.life_starts.clone().unwrap_or_else(|| vec![0]);
        for (k, &a) in starts.iter().enumerate() {
            let b = starts.get(k + 1).copied().unwrap_or(p.positions.len()).min(p.positions.len());
            if a >= b {
                continue;
            }
            let samples = (a..b)
                .map(|i| sample(&p.positions[i], calib.as_ref().and(wp.positions.get(i)), wp.states.get(i)))
                .collect();
            let slot = p.life_slots.as_ref().and_then(|s| s.get(k)).copied();
            let entity = slot.and_then(|s| u16::try_from(s).ok()).map(EntityId);
            let died = slot.is_some_and(|s| deaths.iter().any(|d| d.slot_id == s));
            lives.push(Life { player: pid(p.player_index), entity, died, death: None, until: None, samples });
        }
    }
    if let Some(c) = &calib {
        for p in &ex.unassigned {
            let w = apply_calibration(&p.positions, c);
            let samples = p.positions.iter().zip(&w).map(|(m, w)| sample(m, Some(w), None)).collect();
            lives.push(Life { player: None, entity: None, died: false, death: None, until: None, samples });
        }
    }
    lives.sort_by_key(|l| l.start());
    // Each kill ends the victim's life that started last before it.
    for e in &events {
        let Event::Kill(k) = &e.event else { continue };
        let life =
            lives.iter_mut().filter(|l| l.player == Some(k.victim) && l.start().is_some_and(|s| s <= e.tick)).last();
        if let Some(l) = life.filter(|l| l.death.is_none()) {
            l.death = Some(e.tick);
            // A death the game recorded where the film's scoreboard missed
            // it: the scoreboard is what the lives' deaths come from.
            let frame = clock.frame_at(e.tick).map_or(0, |f| f as i64);
            l.died |= k.scored == Some(true) && !on_scoreboard(k.victim, k.killer, frame);
        }
    }

    let players: Vec<Player> = roster
        .players
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            let kind = match (&p.bot, p.xuid) {
                (Some((bot_id, name)), _) => PlayerKind::Bot { bot_id: *bot_id, name: name.clone() },
                (None, Some(xuid)) => PlayerKind::Human { xuid: Xuid(xuid), gamertag: p.gamertag.clone() },
                (None, None) => return None,
            };
            let team = p.team.and_then(|t| u8::try_from(t).ok()).map(TeamId);
            // A team game's players only: in free for all every designator
            // names team 0.
            let mut teams: Vec<TeamChange> = Vec::new();
            for &(frame, t) in team_history.get(i).into_iter().flatten().filter(|_| has_teams) {
                let Ok(t) = u8::try_from(t) else { continue };
                if teams.last().is_none_or(|c| c.team.0 != t) {
                    teams.push(TeamChange { tick: tick(frame), team: TeamId(t) });
                }
            }
            Some(Player {
                id: PlayerId(u8::try_from(i).ok()?),
                kind,
                team,
                teams,
                present_at_start: p.present_at_start,
                joined: p.first.filter(|_| !p.present_at_start).map(tick),
                left: p.left.map(tick),
            })
        })
        .collect();

    // When each life is over: at its death; a death without a kill, or a
    // life another of the player's follows, at its last sample; the last
    // life of a player who left, when they left.
    for p in &players {
        let mine: Vec<usize> = (0..lives.len()).filter(|&i| lives[i].player == Some(p.id)).collect();
        for (k, &i) in mine.iter().enumerate() {
            let l = &lives[i];
            let followed = k + 1 < mine.len();
            let end = match l.death {
                Some(d) => Some(d),
                None if l.died || followed => l.end(),
                None => None,
            };
            let left = p.left.filter(|_| !followed);
            lives[i].until = match (end, left) {
                (Some(e), Some(l)) => Some(e.min(l)),
                (e, l) => e.or(l),
            };
        }
    }
    for l in lives.iter_mut().filter(|l| l.player.is_none() && l.died) {
        l.until = l.end();
    }
    // A ride is part of a life: a body left seated in a vehicle rides on
    // after the death, the life doesn't.
    for r in &mut rides {
        let life = lives
            .iter()
            .filter(|l| l.player == Some(r.player))
            .find(|l| l.start().is_some_and(|s| s <= r.from) && !l.is_over_at(r.from));
        if let Some(until) = life.and_then(|l| l.until) {
            r.to = r.to.min(until);
        }
    }
    // A vehicle's projectile is its driver's; a part's (a turret's) is the
    // rider in that part.
    for &(i, v, frame) in &vehicle_shots {
        let at = tick(frame);
        let id = ex.vehicle_ident.resolve(v);
        let part = (id != v).then(|| ex.vehicle_ident.tag(v, frame).map(TagId)).flatten();
        let track = vehicles
            .iter()
            .enumerate()
            .filter(|(_, t)| t.entity == EntityId(id as u16) && t.on_map_at(at))
            .max_by_key(|(_, t)| t.span().map(|s| s.0))
            .map(|(k, _)| k);
        let rider = track.and_then(|k| {
            rides.iter().find(|r| {
                r.vehicle == Some(VehicleIndex(k))
                    && r.from <= at
                    && at <= r.to
                    && if part.is_some() { r.part == part } else { r.part.is_none() && r.seat == Some(0) }
            })
        });
        if let Some(r) = rider {
            projectile_flights[i].player = Some(r.player);
        }
    }
    // Vehicle destroys and hijacks: the mode scripts' personal scores.
    if let Some(group) = crate::game::events::group(&scripts) {
        let hits: Vec<(Tick, Option<usize>, Option<PlayerId>, Option<u32>)> = fired
            .as_ref()
            .map_or(&[][..], |f| &f.vehicle_hits[..])
            .iter()
            .map(|&(frame, v, attacker, tag)| {
                let at = tick(frame);
                let id = EntityId(ex.vehicle_ident.resolve(v) as u16);
                let track = vehicles
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.entity == id && t.on_map_at(at))
                    .max_by_key(|(_, t)| t.span().map(|s| s.0))
                    .map(|(i, _)| i);
                (at, track, attacker.and_then(|k| pid(paths[k].player_index)), tag)
            })
            .collect();
        // Each kill's tick, victim, killer, cause and weapon.
        type KillAt = (Tick, PlayerId, Option<PlayerId>, Option<Cause>, Option<TagId>);
        let kills: Vec<KillAt> = events
            .iter()
            .filter_map(|e| match &e.event {
                Event::Kill(k) => Some((e.tick, k.victim, k.killer, k.cause, k.weapon)),
                _ => None,
            })
            .collect();
        // A damage effect's owner as the film's weapon list names it.
        let named = |owner: u32| {
            fired.as_ref().and_then(|ff| ff.named(owner).map(|w| TagId(ff.weapons[w].id))).unwrap_or(TagId(owner))
        };
        let ride_at = |p: PlayerId, t: Tick| rides.iter().rfind(|r| r.player == p && r.from <= t && t <= r.to);
        let mut scored = Vec::new();
        for e in &events {
            let Event::GameEvent(g) = &e.event else { continue };
            let t = e.tick;
            if let Some(&(_, vehicle)) = group.destroys.iter().find(|d| d.0 == g.id) {
                for player in g.players.iter() {
                    // The last hit on a vehicle of that type in the 2 s
                    // before, the player's own first.
                    let recent: Vec<_> = hits
                        .iter()
                        .filter(|h| h.0 <= t + 3 && h.0.0 + 120 >= t.0)
                        .filter(|h| h.1.is_some_and(|i| vehicles[i].vehicle() == Some(vehicle)))
                        .collect();
                    let hit = recent.iter().rfind(|h| h.2 == Some(player)).or(recent.last());
                    let track = hit.and_then(|h| h.1);
                    let riders: Vec<&KillAt> = kills
                        .iter()
                        .filter(|(kt, victim, ..)| {
                            kt.0.abs_diff(t.0) <= 3
                                && track.is_some()
                                && ride_at(*victim, kt.saturating_sub(2)).is_some_and(|r| r.vehicle == track.map(VehicleIndex))
                        })
                        .collect();
                    let killed: PlayerMask = riders.iter().map(|k| k.1).collect();
                    let damage = hit.and_then(|h| h.3).map(TagId);
                    // What destroyed it: the player's last hit on it whose
                    // effect names its weapon (the wreck's own blast names
                    // none), else the weapon a rider they killed with it
                    // died to, else their last shot in the 2 s before.
                    let mine = || recent.iter().rev().filter(|h| h.2 == Some(player) && h.1 == track);
                    let by_hit = mine().find_map(|h| {
                        let (cause, owner) = damage::cause(h.3?);
                        Some((cause, named(owner?)))
                    });
                    let by_rider = riders.iter().filter(|k| k.2 == Some(player)).find_map(|k| Some((k.3?, k.4?)));
                    let by_shot = || {
                        let ff = fired.as_ref()?;
                        let frame = ex.frame_ticks.partition_point(|&x| x < t.0) as i64;
                        let w = fire::shot_before(ff, path_of(player.0 as i32)?, &ex.frame_ticks, frame)?;
                        Some((Cause::Weapon, TagId(ff.weapons[w].id)))
                    };
                    let (cause, weapon) = match by_hit.or(by_rider).or_else(by_shot) {
                        Some((c, w)) => (Some(c), Some(w)),
                        None => (mine().find_map(|h| h.3).map(|t| damage::cause(t).0), None),
                    };
                    let d = VehicleDestroyed { player, vehicle, track: track.map(VehicleIndex), damage, cause, weapon, killed };
                    scored.push(TimedEvent { tick: t, event: Event::VehicleDestroyed(d) });
                }
            }
            if let Some(&(_, vehicle)) = group.hijacks.iter().find(|h| h.0 == g.id) {
                for player in g.players.iter() {
                    let ride = rides
                        .iter()
                        .enumerate()
                        .filter(|(_, r)| r.player == player && r.from.0.abs_diff(t.0) <= 120)
                        .filter(|(_, r)| r.vehicle.is_some_and(|i| vehicles[i.0].vehicle() == Some(vehicle)))
                        .min_by_key(|(_, r)| r.from.0.abs_diff(t.0))
                        .map(|(i, _)| i);
                    // The hijacker boards through a hijack seat while the
                    // rider stays seated until thrown out, a second or two
                    // after the event.
                    let from = ride.and_then(|i| {
                        let mine = rides[i];
                        rides
                            .iter()
                            .filter(|r| r.player != player && r.vehicle == mine.vehicle && r.from <= mine.from)
                            .filter(|r| t <= r.to && r.to.0 <= t.0 + 180)
                            .min_by_key(|r| r.to)
                            .map(|r| r.player)
                    });
                    scored.push(TimedEvent { tick: t, event: Event::Hijack(Hijack { player, vehicle, ride: ride.map(RideIndex), from }) });
                }
            }
        }
        events.extend(scored);
        events.sort_by_key(|e| e.tick);
    }

    // A kill between players on one team the tick before is a betrayal.
    let team_before = |p: PlayerId, t: Tick| {
        players.iter().find(|x| x.id == p).and_then(|x| x.team_at(t.saturating_sub(1)))
    };
    for e in &mut events {
        if let Event::Kill(k) = &mut e.event {
            k.betrayal = k.killer.is_some_and(|killer| {
                killer != k.victim && team_before(killer, e.tick).is_some_and(|t| team_before(k.victim, e.tick) == Some(t))
            });
        }
    }

    // What each player pressed and carried.
    let mut states: BTreeMap<PlayerId, PlayerState> = BTreeMap::new();
    for (&pi, series) in &inputs {
        let Some(p) = pid(pi as i32) else { continue };
        states.entry(p).or_default().inputs = series
            .iter()
            .map(|&(f, forward, left, stance)| Input {
                tick: tick(f),
                forward: forward as i8,
                left: left as i8,
                stance: u8::try_from(stance).ok(),
            })
            .collect();
    }
    for (k, a) in ammo.iter().enumerate() {
        let Some(p) = pid(paths[k].player_index) else { continue };
        let s = states.entry(p).or_default();
        s.ammo =
            a.ammo
                .iter()
                .map(|&(f, slot, loaded, reserve)| Ammo {
                    tick: tick(f),
                    slot,
                    loaded: u32::try_from(loaded).ok(),
                    reserve: u32::try_from(reserve).ok(),
                })
                .collect();
        s.energy = a.energy.iter().map(|&(f, slot, percent)| Energy { tick: tick(f), slot, percent }).collect();
        s.heat = a.heat.iter().map(|&(f, slot, percent, flags)| Heat { tick: tick(f), slot, percent, flags }).collect();
        s.grenades = a.grenades.iter().map(|&(f, counts)| GrenadeCount { tick: tick(f), counts }).collect();
        s.equipment = a
            .equipment
            .iter()
            .map(|&(f, percent, recharge_delay)| EquipmentCharge { tick: tick(f), percent, recharge_delay })
            .collect();
        s.weapons = a
            .weapons
            .iter()
            .map(|&(f, slot, w)| WeaponSlot { tick: tick(f), slot, weapon: w.map(TagId) })
            .collect();
        s.held = a.held.iter().map(|&(f, slot)| HeldSlot { tick: tick(f), slot }).collect();
    }

    let scoreboard = Scoreboard {
        changes: stat_log
            .changes
            .iter()
            .filter_map(|c| {
                let owner = match c.kind {
                    0 => StatOwner::Player(pid(c.id as i32)?),
                    _ => StatOwner::Team(TeamId(u8::try_from(c.id).ok()?)),
                };
                Some(StatChange { tick: tick(c.frame), owner, slot: c.slot, value: c.value, round: c.round })
            })
            .collect(),
        match_clock: stat_log
            .clock
            .iter()
            .map(|c| MatchClock { tick: tick(c.frame), limit: c.limit, left: c.left, state: c.state })
            .collect(),
        engine: match &engine_read {
            Some(g) => {
                g.frames
                    .iter()
                    .enumerate()
                    .map(|(k, &f)| EngineState {
                        tick: tick(f),
                        phase: g.phase[k],
                        lives_left: g
                            .lives
                            .iter()
                            .filter_map(|(&p, series)| {
                                let left = series.get(k).copied().flatten()?;
                                Some((pid(p as i32)?, u32::try_from(left).ok()))
                            })
                            .collect(),
                        rows: g
                            .players
                            .iter()
                            .filter_map(|(&p, series)| Some((StatOwner::Player(pid(p as i32)?), series.get(k)?.to_vec())))
                            .chain(g.teams.iter().filter_map(|(&t, series)| {
                                Some((StatOwner::Team(TeamId(u8::try_from(t).ok()?)), series.get(k)?.to_vec()))
                            }))
                            .collect(),
                    })
                    .collect()
            }
            _ => Vec::new(),
        },
    };

    let world_objects = match world_read {
        Some(read) => read
            .into_iter()
            .map(|o| WorldObject {
                tag: TagId(o.tag),
                entity_type: o.entity_type,
                position: Position::new(o.x, o.y),
                from: tick(o.from),
                removed: o.to.map(tick),
            })
            .collect(),
        _ => Vec::new(),
    };

    let variant = variant_read.map(|v| GameVariant {
        name: v.name,
        description: v.description,
        stat_labels: v.stats,
        respawn_seconds: v.respawn,
        score_to_win: v.score_to_win,
        time_limit_seconds: v.time_limit,
        suicide_penalty_seconds: v.suicide_penalty,
        betrayal_penalty_seconds: v.betrayal_penalty,
        overtime_seconds: v.overtime,
        last_chance_seconds: v.last_chance,
        loadout: Loadout {
            weapons: v.loadout.iter().map(|&t| TagId(t)).collect(),
            random: v.loadout_random,
            equipment: v.equipment.map(TagId),
        },
        settings: v.rules.into_iter().map(|(k, x)| (k.to_string(), x)).collect(),
        flags: v.flags.into_iter().map(str::to_string).collect(),
        options: v
            .options
            .iter()
            .map(|&(hash, value)| {
                let hash = StringId(hash);
                VariantOption { hash, name: game::option_name(hash).map(str::to_string), value }
            })
            .collect(),
        scripts: scripts.iter().cloned().collect(),
        icon: v.icon,
        stat_settings: stat_settings_read.map(|d| StatSettings {
            stats: d
                .stats
                .into_iter()
                .map(|s| StatDefinition {
                    name: s.name,
                    id: StringId(s.id),
                    base: s.base,
                    aggregation: s.aggregation,
                    lower_is_better: s.sort == -1,
                    display: StatDisplay::from_game(s.display),
                    precision: s.precision,
                })
                .collect(),
            scoreboard: d.scoreboard,
            server_30fps: d.server_30fps,
            tick_rate: d.tick_rate,
            kill_cam: d.kill_cam,
            kill_cam_seconds: d.kill_cam_seconds,
            play_of_the_game: d.play_of_the_game,
            machinima: d.machinima,
            spawn_settings: d.spawn_settings.map(TagId),
        }),
    });

    // What the analysis module derives from.
    let accuracy = paths
        .iter()
        .enumerate()
        .filter_map(|(k, p)| {
            Some(AccuracyData {
                player: pid(p.player_index)?,
                projectiles: aim.projectiles.get(k).into_iter().flatten().map(|&f| tick(f)).collect(),
                landed: aim.hits.get(k).into_iter().flatten().map(|&f| tick(f)).collect(),
            })
        })
        .collect();
    let weapons = fired.as_ref().map_or(Vec::new(), |ff| {
        let hit_weapons = crate::weapon_stats::hit_weapons(ff, &ex.frame_ticks);
        let shieldless = vitals.as_ref().is_some_and(|v| v.shieldless());
        crate::weapon_stats::stats(ff, &hit_weapons, shieldless)
            .into_iter()
            .zip(&ff.weapons)
            .filter_map(|(s, w)| {
                let s = s?;
                Some(WeaponProfile {
                    weapon: TagId(w.id),
                    rounds_per_second: s.rounds_per_second,
                    burst: s.burst,
                    magazine: s.magazine,
                    // Engine units to world units, as positions are.
                    velocity: s.velocity.map(|v| v * 10.0),
                    range: s.range.map(|r| r * 10.0),
                    damage: s.damage,
                    hits_to_kill: s.hits_to_kill,
                })
            })
            .collect()
    });

    let header = Header {
        build: raw_header.build.clone().unwrap_or_default(),
        branch: raw_header.branch.clone(),
        started_at: raw_header.start.map(u64::from),
        map_asset_id: raw_header.map_asset_id.map(Guid),
        map_version_id: raw_header.map_version_id.map(Guid),
        level_id: hints.level.or(raw_header.level.map(TagId)),
    };

    Ok(crate::Film {
        #[cfg(feature = "raw")]
        raw: film,
        #[cfg(feature = "raw")]
        params,
        #[cfg(feature = "raw")]
        has_highlights,
        encoding: match layout.mode {
            EncodingMode::PerEntity => Encoding::PerEntity,
            EncodingMode::BotComposite => Encoding::BotComposite,
            EncodingMode::MultiplayerComposite => Encoding::Composite,
        },
        header,
        clock,
        players,
        variant,
        level: level_model,
        level_id: hints.level.or(raw_header.level.map(TagId)),
        coordinates,
        lives,
        vehicles,
        rides,
        world: world_objects,
        ground,
        grenades: grenade_flights,
        projectiles: projectile_flights,
        event_group: crate::game::events::group(&scripts),
        zones: zones_out,
        hill_score,
        events,
        highlights: highlights_out,
        scoreboard,
        states: states.into_iter().collect(),
        analysis: AnalysisData { accuracy, weapons, spawn_factors },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_maybe_gives_back_every_f64_and_none() {
        for v in [0.0, -0.0, 1.5, -2.25e300, f64::MIN_POSITIVE, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -f64::NAN] {
            assert_eq!(Maybe::from(Some(v)).get().map(f64::to_bits), Some(v.to_bits()));
        }
        assert_eq!(Maybe::from(None).get(), None);
        assert_eq!(Maybe::default().get(), None);
        assert_eq!(std::mem::size_of::<SampleState>(), 48);
    }

    #[test]
    fn medals_fix_the_highlight_clock() {
        let hl_ticks: Vec<u32> = (0..2000).collect();
        // Medals at 1, 10, 20 and 25 s for players 0 and 2; each recipient
        // gets an event 13 ticks after the medal's time, among others.
        let medals = [(0, 1000.0), (2, 10_000.0), (0, 20_000.0), (2, 25_000.0)];
        let at = |ms: f64| (ms * crate::lives::TICKS_PER_MS).round() as i64 + 13;
        let mut events: Vec<(i64, u32)> = medals.iter().map(|&(p, ms)| (at(ms), 0x8000_0000u32 >> p)).collect();
        events.extend([(5, 0x8000_0000), (700, 0xa000_0000), (1500, 0x2000_0000)]);
        let zero = medal_clock(&medals, &events, &hl_ticks).unwrap();
        assert!((zero - 13.0).abs() <= 0.5, "{zero}");
        // Too few medals agree: no clock.
        assert_eq!(medal_clock(&medals[..2], &events[..2], &hl_ticks), None);
    }

    #[test]
    fn headshots_join_their_kills() {
        let kill = |killer: u8| {
            Event::Kill(Kill {
                victim: PlayerId(9),
                killer: Some(PlayerId(killer)),
                killer_damage_percent: Some(100),
                assistant: None,
                assistant_damage_percent: None,
                suicide: false,
                headshot: None,
                scored: None,
                cause: None,
                weapon: None,
                position: None,
                inferred: false,
                betrayal: false,
            })
        };
        let at = |t: u32, event: Event| TimedEvent { tick: Tick(t), event };
        let mut events = vec![
            at(100, kill(1)),
            at(101, Event::Headshot(Headshot { player: PlayerId(1) })),
            at(200, Event::Headshot(Headshot { player: PlayerId(2) })),
            at(200, kill(1)),
            at(300, kill(3)),
            at(400, Event::Headshot(Headshot { player: PlayerId(4) })),
        ];
        mark_headshots(&mut events);
        let marks: Vec<Option<bool>> = events
            .iter()
            .filter_map(|e| match &e.event {
                Event::Kill(k) => Some(k.headshot),
                _ => None,
            })
            .collect();
        assert_eq!(marks, [Some(true), Some(false), Some(false)]);
    }
}
