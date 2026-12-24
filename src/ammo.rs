//! Each player's weapons' ammunition and heat, grenades and equipment energy
//! over time, from the payload walker's biped and equipment updates.
//!
//! A biped carries four weapon slots' state, as its type info carries the
//! weapons (`components::Fields::loaded`, `reserve`, `heat`): an update lists
//! only the slots that changed, so each value holds until the next. The
//! slots line up with the weapons by the readers' slot index. The grenade
//! counts are in the throws' type order: count k is grenade type k + 1.
//! Equipment is an object of its own; its energy and recharge go to the
//! player whose biped it is attached to.
//!
//! The game can make a second biped for a player who has one, for seconds or
//! for a whole round: in 12 of 15 Grifball films, 865 with the default
//! Assault Rifle in their first slot. What it carries is not what the player
//! holds, and their own biped, unchanged, sends nothing to correct it. Such a
//! biped is told by when it was there ([`Log::players`]) and left out.

use crate::components::{Fields, Parent};
use crate::payload::{OpKind, Payload, BIPED};
use crate::types::PlayerPath;
use std::collections::HashMap;

/// The equipment entity type.
const EQUIPMENT: u32 = 37;

/// One player's state changes, frames on the positions' clock; -1 for a
/// value not yet known.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlayerAmmo {
    /// (frame, slot, rounds loaded, rounds in reserve).
    pub ammo: Vec<(i64, u32, i32, i32)>,
    /// (frame, slot, the weapon's 0..1 fraction as a percent): energy
    /// weapons' (the Plasma Pistol, Pulse Carbine, Ravager, Stalker Rifle and
    /// Gravity Hammer send it, never a magazine).
    pub energy: Vec<(i64, u32, i32)>,
    /// (frame, slot, heat percent, flags): flags as `Fields::heat`.
    pub heat: Vec<(i64, u32, i32, u32)>,
    /// (frame, frag, plasma, dynamo, spike).
    pub grenades: Vec<(i64, [u32; 4])>,
    /// (frame, equipment energy percent, ticks before it recharges).
    pub equipment: Vec<(i64, i32, i32)>,
    /// (frame, slot, the weapon's tag; None for an empty slot).
    pub weapons: Vec<(i64, u32, Option<u32>)>,
    /// (frame, the weapon slot the biped holds).
    pub held: Vec<(i64, u32)>,
}

/// A biped that sends nothing for this long is taken to be over: those the game
/// leaves in place when a round ends can send a word long after.
const SILENCE: i64 = 300;

/// What one entry said of a player's biped.
#[derive(Clone, Copy, Debug)]
enum Said {
    Ammo(usize, (i32, i32)),
    Energy(usize, i32),
    Heat(usize, (i32, u32)),
    Grenades([u32; 4]),
    Weapon(usize, Option<u32>),
    Held(u32),
    /// The biped's equipment: energy percent and the recharge's ticks left.
    Equipment(i32, i32),
}

/// When a biped was there: from its create (else its first word) to its last
/// word before the first [`SILENCE`].
#[derive(Debug)]
struct Span {
    who: usize,
    from: i64,
    to: i64,
}

/// What the players' bipeds said, in the film's order.
#[derive(Debug, Default)]
pub struct Log {
    said: Vec<(i64, i32, Said)>,
    spans: HashMap<i32, Span>,
}

impl Log {
    fn word(&mut self, slot: i32, who: usize, frame: i64, made: bool) {
        let span = self.spans.entry(slot).or_insert(Span { who, from: frame, to: frame });
        if made {
            (span.from, span.to) = (frame, frame);
        } else if frame - span.to <= SILENCE {
            span.to = frame;
        }
    }

    /// Whether a biped is beside its player's own: another of theirs was there
    /// before it and after it.
    fn beside(&self, slot: i32) -> bool {
        let Some(it) = self.spans.get(&slot) else { return false };
        self.spans.values().any(|own| own.who == it.who && own.from < it.from && own.to > it.to)
    }

    /// Each player's state changes, read from their own bipeds.
    pub fn players(&self, count: usize) -> Vec<PlayerAmmo> {
        let mut out = vec![PlayerAmmo::default(); count];
        let mut last_ammo = HashMap::new();
        let mut last_energy = HashMap::new();
        let mut last_heat = HashMap::new();
        let mut last_grenades = HashMap::new();
        let mut last_weapon = HashMap::new();
        let mut last_held = HashMap::new();
        let beside: HashMap<i32, bool> = self.spans.keys().map(|&slot| (slot, self.beside(slot))).collect();
        for &(frame, slot, said) in &self.said {
            if beside[&slot] {
                continue;
            }
            let who = self.spans[&slot].who;
            let o = &mut out[who];
            match said {
                Said::Ammo(k, a) => push_change(&mut last_ammo, (who, k), a, &mut o.ammo, (frame, k as u32, a.0, a.1)),
                Said::Energy(k, e) => push_change(&mut last_energy, (who, k), e, &mut o.energy, (frame, k as u32, e)),
                Said::Heat(k, h) => push_change(&mut last_heat, (who, k), h, &mut o.heat, (frame, k as u32, h.0, h.1)),
                Said::Grenades(g) => push_change(&mut last_grenades, who, g, &mut o.grenades, (frame, g)),
                Said::Weapon(k, tag) => push_change(&mut last_weapon, (who, k), tag, &mut o.weapons, (frame, k as u32, tag)),
                Said::Held(h) => push_change(&mut last_held, who, h, &mut o.held, (frame, h)),
                Said::Equipment(energy, ticks) => {
                    // The recharge counts down a tick at a time: its start is
                    // kept, and the steps that follow it are left out.
                    let last = o.equipment.last().copied();
                    let counting = last.is_some_and(|(f, e, left)| {
                        let (spent, frames) = (i64::from(left - ticks), frame - f);
                        e == energy && ticks > 0 && (frames..=2 * frames + 2).contains(&spent)
                    });
                    if !counting && last.map(|x| (x.1, x.2)) != Some((energy, ticks)) {
                        o.equipment.push((frame, energy, ticks));
                    }
                }
            }
        }
        out
    }
}

/// A biped's weapon state as of its last update.
#[derive(Clone, Copy, Default)]
struct Slots {
    ammo: [(i32, i32); 4],
    energy: [i32; 4],
    heat: [(i32, u32); 4],
}

/// The unarmed weapon a biped holds before it spawns.
const UNARMED: u32 = 0x0000_7ca9;

fn percent(v: f64) -> i32 {
    f64::round(v * 100.0) as i32
}

/// Push `v` when it differs from the last value pushed for the same key.
fn push_change<K: Eq + std::hash::Hash, V: PartialEq + Copy, T>(
    last: &mut HashMap<K, V>,
    key: K,
    v: V,
    out: &mut Vec<T>,
    item: T,
) {
    if last.get(&key) != Some(&v) {
        last.insert(key, v);
        out.push(item);
    }
}

pub fn reader<'a>(paths: &'a [PlayerPath], log: &'a mut Log) -> impl FnMut(usize, &[u8], &Payload) + 'a {
    let owner: HashMap<i32, usize> =
        paths.iter().enumerate().flat_map(|(k, p)| p.life_slots.iter().flatten().map(move |&s| (s, k))).collect();
    let mut bipeds: HashMap<i32, Slots> = HashMap::new();
    // The slot of each biped index's current life, for equipment's parents (a
    // unit handle names the index only).
    let mut current: HashMap<u32, i32> = HashMap::new();
    // Equipment: its holder's slot, energy and recharge.
    let mut equipment: HashMap<u32, (Option<i32>, i32, i32)> = HashMap::new();
    move |frame, _, p| {
        let frame = frame as i64;
        for op in &p.ops {
            let theirs = op.biped_id().filter(|_| op.entity_type == Some(BIPED));
            if let Some((slot, &who)) = theirs.and_then(|s| Some((s, owner.get(&s)?))) {
                log.word(slot, who, frame, matches!(op.kind, OpKind::Create { .. }));
            }
            let fields: Option<&Fields> = match &op.kind {
                OpKind::Update { fields, .. } => Some(fields),
                OpKind::Create { .. } => op.init.as_deref(),
                OpKind::Delete => {
                    equipment.remove(&op.index);
                    None
                }
            };
            let Some(f) = fields else { continue };
            match op.entity_type {
                Some(BIPED) if (512..768).contains(&op.index) => {
                    let Some(slot) = op.biped_id() else { continue };
                    current.insert(op.index, slot);
                    let s = bipeds.entry(slot).or_insert(Slots {
                        ammo: [(-1, -1); 4],
                        energy: [-1; 4],
                        heat: [(-1, 0); 4],
                    });
                    for k in 0..4 {
                        if let Some((rounds, fraction)) = f.loaded[k] {
                            s.ammo[k].0 = rounds as i32;
                            s.energy[k] = fraction.map_or(-1, percent);
                        }
                        if let Some(r) = f.reserve[k] {
                            s.ammo[k].1 = r as i32;
                        }
                        if let Some((h, flags)) = f.heat[k] {
                            s.heat[k] = (percent(h), flags);
                        }
                    }
                    if !owner.contains_key(&slot) {
                        continue;
                    }
                    let mut say = |said| log.said.push((frame, slot, said));
                    for k in 0..4 {
                        if f.loaded[k].is_some() || f.reserve[k].is_some() {
                            say(Said::Ammo(k, s.ammo[k]));
                            if s.energy[k] >= 0 {
                                say(Said::Energy(k, s.energy[k]));
                            }
                        }
                        if f.heat[k].is_some() {
                            say(Said::Heat(k, s.heat[k]));
                        }
                    }
                    if let Some(g) = f.grenades {
                        say(Said::Grenades(g));
                    }
                    for (k, w) in f.weapons.iter().enumerate() {
                        let Some(w) = w else { continue };
                        say(Said::Weapon(k, w.map(|(tag, _)| tag).filter(|&t| t != UNARMED)));
                    }
                    // The desired weapon set's first slot is the slot held.
                    if let Some((Some(h), _)) = f.weapon_slots {
                        say(Said::Held(h));
                    }
                }
                Some(EQUIPMENT) => {
                    let e = equipment.entry(op.index).or_insert((None, -1, -1));
                    match f.parent {
                        Some(Some(Parent::Unit(u))) if u < 256 => {
                            e.0 = current.get(&(512 + u)).copied();
                        }
                        Some(_) => e.0 = None,
                        None => {}
                    }
                    if let Some(v) = f.energy {
                        e.1 = percent(v);
                    }
                    if let Some(t) = f.recharge {
                        e.2 = t as i32;
                    }
                    if f.energy.is_none() && f.recharge.is_none() {
                        continue;
                    }
                    let Some(slot) = e.0.filter(|s| owner.contains_key(s)) else { continue };
                    if e.1 >= 0 {
                        log.said.push((frame, slot, Said::Equipment(e.1, e.2)));
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payload::EntityOp;

    const HAMMER: u32 = 0x841a_c5e5;
    const RIFLE: u32 = 0x0000_8595;
    const SWORD: u32 = 0x4ff3_937e;

    /// A biped's entry at `index`, with `weapon` in its first slot when given one.
    fn entry(index: u32, create: bool, weapon: Option<u32>, dead: bool) -> EntityOp {
        let mut fields = Fields::default();
        fields.weapons[0] = weapon.map(|tag| Some((tag, 0)));
        fields.dead = dead.then_some((true, None));
        let mut op = if create {
            let mut op = EntityOp::test(index, 1, OpKind::Create { tag: None });
            op.init = Some(Box::new(fields));
            op
        } else {
            EntityOp::test(index, 1, OpKind::Update { list: Vec::new(), fields })
        };
        op.entity_type = Some(BIPED);
        op
    }

    fn gone(index: u32) -> EntityOp {
        let mut op = EntityOp::test(index, 1, OpKind::Delete);
        op.entity_type = Some(BIPED);
        op
    }

    /// The weapons read for one player of the bipeds at 512 to 514, from each frame's entries.
    fn weapons(frames: Vec<Vec<EntityOp>>) -> Vec<(i64, u32, Option<u32>)> {
        let slots = (512..515).filter_map(|i| gone(i).biped_id()).collect();
        let paths = [PlayerPath {
            player_index: 0,
            is_bot: false,
            team_id: None,
            positions: Vec::new(),
            life_slots: Some(slots),
            life_starts: None,
        }];
        let mut log = Log::default();
        {
            let mut read = reader(&paths, &mut log);
            for (frame, ops) in frames.into_iter().enumerate() {
                read(frame, &[], &Payload { ops, ..Payload::default() });
            }
        }
        log.players(1).remove(0).weapons
    }

    #[test]
    fn a_second_body_beside_a_live_one_changes_nothing() {
        let read = weapons(vec![
            vec![entry(512, true, Some(HAMMER), false)],
            vec![entry(513, true, Some(RIFLE), false)],
            vec![gone(513)],
            vec![entry(512, false, None, false)],
        ]);
        assert_eq!(read, [(0, 0, Some(HAMMER))]);
    }

    #[test]
    fn a_second_body_beside_a_dead_one_is_not_the_next_life() {
        let read = weapons(vec![
            vec![entry(512, true, Some(HAMMER), false)],
            vec![entry(512, false, Some(SWORD), true)],
            vec![entry(513, true, Some(RIFLE), false)],
            vec![gone(513)],
            // The next life comes as the dead body goes
            vec![entry(514, true, Some(HAMMER), false), gone(512)],
            vec![entry(514, false, Some(SWORD), false)],
        ]);
        assert_eq!(read, [(0, 0, Some(HAMMER)), (1, 0, Some(SWORD)), (4, 0, Some(HAMMER)), (5, 0, Some(SWORD))]);
    }

    #[test]
    fn a_body_the_last_round_left_there_does_not_hide_the_next_ones() {
        let mut frames = vec![vec![entry(512, true, Some(HAMMER), false)], vec![entry(513, true, Some(SWORD), false)]];
        frames.resize_with(400, Vec::new);
        // A word of it long after
        frames.push(vec![entry(512, false, None, false)]);
        assert_eq!(weapons(frames), [(0, 0, Some(HAMMER)), (1, 0, Some(SWORD))]);
    }

    #[test]
    fn a_body_is_there_from_its_create_whatever_was_said_of_it_before() {
        let read = weapons(vec![
            vec![entry(512, true, Some(HAMMER), false)],
            vec![entry(513, false, None, false)],
            vec![gone(512)],
            vec![entry(513, true, Some(SWORD), false)],
        ]);
        assert_eq!(read, [(0, 0, Some(HAMMER)), (3, 0, Some(SWORD))]);
    }
}
