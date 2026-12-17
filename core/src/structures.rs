//! Which of each team's objectives still stand, and when each fell, for the
//! Companion's Events widget (14 Dec 2026). Read only while the app asks for
//! it ([`crate::protocol::ToReader::WantStructures`]).
//!
//! The minimap's panel (`CCitadel_UI_ObjectivesMap`, one object kept across
//! matches, found by its class name as the damage panel is) holds two 16 bit
//! masks, one a team: a bit per objective, cleared when it falls, all set
//! again when the match is over. The bits are the match record's:
//!
//! | bit | objective |
//! | --- | --- |
//! | 0 | not an objective: see below |
//! | 1 to 4 | lane guardians, by lane |
//! | 5 to 8 | walkers, by lane |
//! | 9 | the patron (cleared when it drops to its second form) |
//! | 10, 11 | the shrines |
//! | 12 to 15 | base guardians, by lane (cleared when the first of a pair dies) |
//!
//! The lanes numbered 1, 4 and 6 are the first, third and fourth of each
//! four; the second's bits stay set all match. Proved in a bot match against
//! the objectives' own entities: one team's mask went fffd, ffed, efc5, ef45,
//! a345, 2345, 2145 as its guardians, a walker, both shrines, base guardians
//! and patron went, the other's stopped at ffc5 for its four.
//!
//! Bit 0 is the core's in the match record, but here it cleared the second a
//! team killed the mid boss (a bot match of 14 Dec 2026: the mid boss's health
//! read 0 and the killers' bit 0 cleared in the same read, the rejuvenator's
//! credits following nine seconds on). It is left out of the falls, and coming
//! back does not make the masks another match's.
//!
//! Which mask is whose is checked, not assumed: each team's own object
//! (`C_CitadelTeam`) says how many of its objectives are alive, and a mask
//! belongs to the team whose count it fits ([`swapped`]). Those fields are
//! schema: m_iTeamNum, m_nBossesAlive, m_nBossesMax, m_nFlexSlotsUnlocked.
//! The last is a bit a slot, not a count: it read 0, 2, 6, 14 as a team took
//! the other's first, second and third walker.
//!
//! With them go the Unstable Rift, from the rules ([`crate::rules::Rift`]),
//! and the buffs our own team's heroes pick up: the bridge buffs and the Soul
//! Urn, each a modifier on the hero. A hero (`C_CitadelPlayerPawn`, found by
//! its class in the same look as the panel) holds a pointer to its modifiers'
//! owner, and that a vector of them; a modifier is told by its class and says
//! when it began and how long it lasts (schema: m_pModifierProp, m_vecModifiers,
//! m_nSerialNumber, m_flCreationTime, m_flDuration, the hero's m_hController).
//! Read in a bot match of 14 Dec 2026: our hero's Gun, Movement, Casting and
//! Survival buffs each began when taken, lasted 160 s and left its list at
//! that second. Only our own team's heroes are read: the other team's are in
//! memory only while in sight.

use serde::{Deserialize, Serialize};

use crate::rules::Rift;

pub const MAP_CLASS: &[u8] = b".?AVCCitadel_UI_ObjectivesMap@@\0";
pub const TEAM_CLASS: &[u8] = b".?AVC_CitadelTeam@@\0";
/// From the panel's start: the two masks, eight bytes each.
pub const MASKS_AT: usize = 0x38;
pub const MASKS_BYTES: usize = 0x10;
/// From a team object's start (schema, client.dll of 14 Dec 2026).
pub const TEAM_NUMBER_AT: usize = 0x3EF;
pub const TEAM_COUNTS_AT: usize = 0x6B8;
pub const TEAM_COUNTS_BYTES: usize = 0xC;
pub const HERO_CLASS: &[u8] = b".?AVC_CitadelPlayerPawn@@\0";
/// From a hero's start (schema, client.dll of 14 Dec 2026): its team is at
/// `TEAM_NUMBER_AT` as a team object's is.
pub const HERO_MODIFIERS_AT: usize = 0x348;
pub const HERO_PLAYER_AT: usize = 0x1050;
/// From the modifiers' owner: how many, four bytes of nothing, where.
pub const MODIFIERS_AT: usize = 0x40;
pub const MODIFIERS_BYTES: usize = 0x10;
/// More modifiers than a hero carries (about 20 to 30 as read).
pub const MOST_MODIFIERS: usize = 256;
/// From a modifier's start.
pub const MODIFIER_SERIAL_AT: usize = 0x28;
pub const MODIFIER_BEGAN_AT: usize = 0x30;
pub const MODIFIER_LASTS_AT: usize = 0x34;
pub const MODIFIER_BYTES: usize = 0x38;
/// The classes of the buffs told to the app.
pub const BUFF_CLASSES: [(&[u8], BuffKind); 6] = [
    (b".?AVCCitadel_Modifier_PowerUp_Gun@@\0", BuffKind::Gun),
    (b".?AVCCitadel_Modifier_PowerUp_Movement@@\0", BuffKind::Movement),
    (b".?AVCCitadel_Modifier_PowerUp_Casting@@\0", BuffKind::Casting),
    (b".?AVCCitadel_Modifier_PowerUp_Survival@@\0", BuffKind::Survival),
    (b".?AVCCitadel_Modifier_PowerUp_Souls@@\0", BuffKind::Souls),
    (b".?AVCCitadel_Modifier_HoldingGoldenIdol@@\0", BuffKind::Urn),
];
/// More objectives than a team has (15 in a match of three lanes).
const MOST_BOSSES: u32 = 64;
/// Bit 0: not an objective (the top of this file).
const NOT_ONE: u16 = 1;
const PATRON: u16 = 1 << 9;

fn u32_at(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

/// The two masks from the `MASKS_BYTES` at the panel's `MASKS_AT`, in the
/// order the panel holds them. None when they are not masks: more than
/// sixteen bits, or both empty (a panel the game has not filled yet).
pub fn masks(buf: &[u8]) -> Option<[u16; 2]> {
    let one = |at: usize| -> Option<u16> {
        let wide = u64::from_le_bytes(buf.get(at..at + 8)?.try_into().ok()?);
        u16::try_from(wide).ok()
    };
    let both = [one(0)?, one(8)?];
    (both != [0, 0]).then_some(both)
}

/// What a team's own object says of its objectives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TeamCounts {
    pub alive: u32,
    pub max: u32,
    /// How many flex slots it has unlocked.
    pub flex: u32,
}

/// The counts from the `TEAM_COUNTS_BYTES` at a team object's
/// `TEAM_COUNTS_AT`. None when they are not a playing team's.
pub fn team_counts(buf: &[u8]) -> Option<TeamCounts> {
    let slots = u32_at(buf, 8)?;
    let counts = TeamCounts { alive: u32_at(buf, 0)?, max: u32_at(buf, 4)?, flex: slots.count_ones() };
    (counts.max > 0 && counts.max <= MOST_BOSSES && counts.alive <= counts.max && slots < 0x100).then_some(counts)
}

/// Whether a team that has lost `lost` objectives can be the one `mask` is
/// about. Bit 0 and the patron's clear with nothing of the team's dying, and a
/// base guardian's clears at the first of two, so the mask gives a range. One
/// either way is allowed for the moment between the two being written.
pub fn fits(mask: u16, lost: u32) -> bool {
    let gone = !mask;
    let cleared = gone.count_ones();
    let free = (gone & (NOT_ONE | PATRON)).count_ones();
    let pairs = (gone >> 12).count_ones();
    cleared - free <= lost + 1 && lost <= cleared + pairs + 1
}

/// Whether the panel holds team 3's mask first: true only when the masks
/// cannot be teams 2 and 3 in that order by the teams' own counts (`lost`,
/// team 2's then team 3's) and can be the other way round.
pub fn swapped(masks: [u16; 2], lost: [u32; 2]) -> bool {
    let straight = fits(masks[0], lost[0]) && fits(masks[1], lost[1]);
    let crossed = fits(masks[0], lost[1]) && fits(masks[1], lost[0]);
    !straight && crossed
}

/// One objective falling.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Fall {
    /// Which of the message's two `sides` lost it: 0 or 1.
    pub side: u8,
    /// Which objective (the table at the top of this file).
    pub bit: u8,
    /// The match clock when it was seen to fall, in seconds; None for one
    /// that had fallen before the reading began, and for one seen to fall
    /// while the match clock was not known yet (it is filled in once it is).
    pub clock: Option<f32>,
}

/// What became of an Unstable Rift.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiftKind {
    /// Its warning began.
    Opening,
    /// A team took it.
    Secured,
    /// It went with no team taking it.
    Faded,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RiftEvent {
    pub kind: RiftKind,
    /// The team that took it.
    pub team: Option<u8>,
    /// The match clock, in seconds; None for a warning that began before
    /// the reading did.
    pub clock: Option<f32>,
}

/// A buff a hero picks up. The names are the game's own for the bridge buffs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuffKind {
    Gun,
    Movement,
    Casting,
    Survival,
    Souls,
    /// The Soul Urn picked up.
    Urn,
    /// The Soul Urn no longer carried: delivered or dropped.
    UrnDown,
}

/// One buff on a hero, as read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Held {
    /// The entity index of the hero's player.
    pub who: u16,
    pub serial: u32,
    pub kind: BuffKind,
    /// The game time it began, and the seconds it lasts (below zero: until removed).
    pub began: f32,
    pub lasts: f32,
}

/// The buff from a modifier's first `MODIFIER_BYTES`, when they read as one.
pub fn held(who: u16, kind: BuffKind, modifier: &[u8]) -> Option<Held> {
    let f = |at: usize| Some(f32::from_le_bytes(modifier.get(at..at + 4)?.try_into().ok()?));
    let (began, lasts) = (f(MODIFIER_BEGAN_AT)?, f(MODIFIER_LASTS_AT)?);
    (began > 0.0 && began < 86_400.0 && (-1.0..=3600.0).contains(&lasts)).then_some(Held {
        who,
        serial: u32_at(modifier, MODIFIER_SERIAL_AT)?,
        kind,
        began,
        lasts,
    })
}

/// The modifiers' count and address from the `MODIFIERS_BYTES` at their
/// owner's `MODIFIERS_AT`.
pub fn modifiers(buf: &[u8]) -> Option<(usize, usize)> {
    let count = usize::try_from(u32_at(buf, 0)?).ok()?;
    let at = usize::try_from(u64::from_le_bytes(buf.get(8..16)?.try_into().ok()?)).ok()?;
    (count <= MOST_MODIFIERS && (count == 0 || (0x10000..0x7FFF_FFFF_FFFF).contains(&at))).then_some((count, at))
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BuffEvent {
    /// The entity index of the hero's player (`Structures::us` is ours).
    pub who: u16,
    pub kind: BuffKind,
    /// The match clock when it began, in seconds.
    pub clock: Option<f32>,
    /// The seconds it lasts; 0 for one with no set end.
    pub lasts: f32,
}

/// One team's objectives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Side {
    /// 2 or 3.
    pub team: u8,
    /// A bit per objective, set while it stands.
    pub mask: u16,
    /// How many of its objectives are alive and how many it began with, and
    /// the flex slots it has unlocked; None when its object was not found.
    pub alive: Option<u32>,
    pub max: Option<u32>,
    pub flex: Option<u32>,
}

/// What the app is sent each time anything here changes.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Structures {
    /// Goes up by one each match: the app drops what it kept under the old.
    pub run: u32,
    /// The match clock when read, in seconds; 0 when it is not known.
    pub clock: f32,
    pub sides: [Side; 2],
    /// Every objective that has fallen this match, oldest first.
    pub falls: Vec<Fall>,
    /// What the match's Unstable Rifts did, oldest first.
    #[serde(default)]
    pub rifts: Vec<RiftEvent>,
    /// The buffs our team's heroes were seen with, oldest first.
    #[serde(default)]
    pub buffs: Vec<BuffEvent>,
    /// The entity index of our own player, when known.
    #[serde(default)]
    pub us: Option<u16>,
    /// The match clock when the open Unstable Rift closes, while one is open
    /// and no team has taken it yet; None otherwise, and from readers before
    /// 16 Dec 2026.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rift_ends: Option<f32>,
}

/// The match's falls, kept as the masks are read.
#[derive(Debug, Default)]
pub struct Tally {
    run: u32,
    masks: Option<[u16; 2]>,
    /// Sticks for the match once the teams' counts show it.
    swapped: bool,
    falls: Vec<Fall>,
    /// Falls seen while the match clock was not known: which, and when on
    /// the reader's own clock.
    unstamped: Vec<(usize, f32)>,
    rift: Option<Rift>,
    /// A rift is in its warning or open, and whether a team has taken it.
    rift_open: bool,
    rift_taken: bool,
    /// When the open rift closes, by the match clock.
    rift_ends: Option<f32>,
    rifts: Vec<RiftEvent>,
    buffs: Vec<BuffEvent>,
    /// Every buff told already, by hero and serial.
    told: Vec<(u16, u32)>,
    /// The urns being carried.
    carried: Vec<(u16, u32)>,
}

impl Tally {
    pub fn run(&self) -> u32 {
        self.run
    }

    pub fn falls(&self) -> &[Fall] {
        &self.falls
    }

    /// Starts again for another match.
    pub fn restart(&mut self) {
        *self = Self { run: self.run.wrapping_add(1), ..Self::default() };
    }

    /// Which team each of the panel's two masks is about, first then second.
    pub fn teams(&self) -> [u8; 2] {
        if self.swapped { [3, 2] } else { [2, 3] }
    }

    /// Takes one reading of the panel's masks (`now`, in the panel's order)
    /// at match clock `clock`, with what each team has lost where its object
    /// reads (team 2's then team 3's). `at` is the reader's own clock in
    /// seconds, any that only runs forward: a fall seen before the match
    /// clock is known is given its time from it once the clock is.
    /// Returns whether anything changed.
    ///
    /// An objective cannot stand again, so a mask with a bit back is another
    /// match's: the tally starts again from it.
    pub fn read(&mut self, now: [u16; 2], clock: Option<f32>, lost: Option<[u32; 2]>, at: f32) -> bool {
        let now = [now[0] | NOT_ONE, now[1] | NOT_ONE];
        let mut changed = false;
        if self.masks.is_some_and(|was| (now[0] & !was[0]) != 0 || (now[1] & !was[1]) != 0) {
            self.restart();
            changed = true;
        }
        let first = self.masks.is_none();
        let was = self.masks.unwrap_or([u16::MAX; 2]);
        for side in 0..2_u8 {
            let fell = was[side as usize] & !now[side as usize];
            for bit in (0..16_u8).filter(|bit| fell & (1 << bit) != 0) {
                if !first && clock.is_none() {
                    self.unstamped.push((self.falls.len(), at));
                }
                self.falls.push(Fall { side, bit, clock: if first { None } else { clock } });
                changed = true;
            }
        }
        if let Some(clock) = clock {
            for (which, then) in self.unstamped.drain(..) {
                if let Some(fall) = self.falls.get_mut(which) {
                    fall.clock = Some((clock - (at - then)).max(0.0));
                    changed = true;
                }
            }
        }
        if !self.swapped && lost.is_some_and(|lost| swapped(now, lost)) {
            self.swapped = true;
            changed = true;
        }
        self.masks = Some(now);
        changed || first
    }

    /// Takes one reading of the rift at game time `now`; `clock_at` gives the
    /// match clock at a game time. Returns whether anything happened.
    ///
    /// One taken before the reading began is still told, with its own time:
    /// the rules keep the last. A rift going with none taking it is the
    /// game's "Rift Faded Away", not yet seen read.
    pub fn rift(&mut self, rift: Rift, now: f32, clock_at: impl Fn(f32) -> f32) -> bool {
        let before = self.rifts.len();
        let was = self.rift.replace(rift);
        if let (Some(began), false) = (rift.began, self.rift_open) {
            self.rift_open = true;
            self.rift_taken = false;
            // first seen already open, its warning began before the reading
            self.rifts.push(RiftEvent { kind: RiftKind::Opening, team: None, clock: rift.ends.is_none().then(|| clock_at(began)) });
        }
        if let Some((team, at)) = rift.scored {
            // another match's is later than this one's game time, or before its start
            if was.and_then(|w| w.scored) != Some((team, at)) && at <= now + 1.0 && clock_at(at) >= 0.0 {
                self.rift_taken = true;
                self.rifts.push(RiftEvent { kind: RiftKind::Secured, team: Some(team), clock: Some(clock_at(at)) });
            }
        }
        if rift.began.is_none() && self.rift_open {
            self.rift_open = false;
            if !self.rift_taken {
                self.rifts.push(RiftEvent { kind: RiftKind::Faded, team: None, clock: Some(clock_at(now)) });
            }
        }
        // Its open spell's end, which the warning does not have yet.
        let ends = if self.rift_open && !self.rift_taken { rift.ends.map(&clock_at) } else { None };
        let moved = ends.map(f32::round) != self.rift_ends.map(f32::round);
        self.rift_ends = ends;
        self.rifts.len() != before || moved
    }

    /// Takes one reading of our team's heroes' buffs at game time `now`:
    /// `read` names the heroes whose modifiers read, `held` the buffs on
    /// them. Returns whether anything happened.
    pub fn buffs(&mut self, read: &[u16], held: &[Held], now: f32, clock_at: impl Fn(f32) -> f32) -> bool {
        let before = self.buffs.len();
        for h in held.iter().filter(|h| h.began <= now + 1.0) {
            if self.told.contains(&(h.who, h.serial)) {
                continue;
            }
            self.told.push((h.who, h.serial));
            self.buffs.push(BuffEvent { who: h.who, kind: h.kind, clock: Some(clock_at(h.began)), lasts: h.lasts.max(0.0) });
            if h.kind == BuffKind::Urn {
                self.carried.push((h.who, h.serial));
            }
        }
        let mut down = Vec::new();
        self.carried.retain(|&(who, serial)| {
            let gone = read.contains(&who) && !held.iter().any(|h| h.who == who && h.serial == serial);
            if gone {
                down.push(who);
            }
            !gone
        });
        for who in down {
            self.buffs.push(BuffEvent { who, kind: BuffKind::UrnDown, clock: Some(clock_at(now)), lasts: 0.0 });
        }
        self.buffs.len() != before
    }

    /// The message for the app, with each team's counts where they read
    /// (team 2's then team 3's) and our own player's entity index.
    pub fn message(&self, clock: Option<f32>, counts: [Option<TeamCounts>; 2], us: Option<u16>) -> Option<Structures> {
        let masks = self.masks?;
        let teams = self.teams();
        let side = |i: usize| {
            let own = counts[usize::from(teams[i] - 2)];
            Side { team: teams[i], mask: masks[i], alive: own.map(|c| c.alive), max: own.map(|c| c.max), flex: own.map(|c| c.flex) }
        };
        Some(Structures {
            run: self.run,
            clock: clock.unwrap_or(0.0),
            sides: [side(0), side(1)],
            falls: self.falls.clone(),
            rifts: self.rifts.clone(),
            buffs: self.buffs.clone(),
            us,
            rift_ends: self.rift_ends,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel(a: u64, b: u64) -> Vec<u8> {
        [a.to_le_bytes(), b.to_le_bytes()].concat()
    }

    #[test]
    fn masks_are_two_sixteen_bit_words() {
        assert_eq!(masks(&panel(0xefc5, 0xffed)), Some([0xefc5, 0xffed]));
        assert_eq!(masks(&panel(0xffff, 0xffff)), Some([0xffff, 0xffff]));
        // a pointer, or a panel the game has not filled, is not a mask
        assert_eq!(masks(&panel(0x0342_3acc_cce0, 0xffff)), None);
        assert_eq!(masks(&panel(0, 0)), None);
        assert_eq!(masks(&panel(0xffff, 0xffff)[..12]), None);
    }

    #[test]
    fn team_counts_are_refused_when_not_a_playing_team() {
        let raw = |alive: u32, max: u32, flex: u32| [alive.to_le_bytes(), max.to_le_bytes(), flex.to_le_bytes()].concat();
        assert_eq!(team_counts(&raw(13, 15, 0)), Some(TeamCounts { alive: 13, max: 15, flex: 0 }));
        // the flex slots are a bit each: 14 is three of them
        assert_eq!(team_counts(&raw(11, 15, 14)), Some(TeamCounts { alive: 11, max: 15, flex: 3 }));
        // the spectator and neutral teams hold zeros
        assert_eq!(team_counts(&raw(0, 0, 0)), None);
        assert_eq!(team_counts(&raw(16, 15, 0)), None);
        assert_eq!(team_counts(&raw(3, 15, 900)), None);
    }

    /// The bot match of 14 Dec 2026, as read: the first mask was team 2's
    /// all match, by each team's own count at every step.
    #[test]
    fn the_bot_match_masks_fit_their_own_teams() {
        // (first mask, second mask, team 2 lost, team 3 lost)
        let seen = [
            (0xffed_u16, 0xffed_u16, 2_u32, 2_u32),
            (0xefc5, 0xffed, 6, 2),
            (0xef45, 0xffc5, 7, 4),
            (0xa345, 0xffc5, 11, 4),
            (0x2345, 0xffc5, 12, 4),
            (0x2145, 0xffc5, 12, 4),
        ];
        for (a, b, lost2, lost3) in seen {
            assert!(fits(a, lost2) && fits(b, lost3), "{a:#x} {b:#x}");
            assert!(!swapped([a, b], [lost2, lost3]), "{a:#x} {b:#x}");
        }
        // the same readings with the masks the other way round are told apart
        // once the teams' losses differ by more than the slack
        assert!(swapped([0xffed, 0xefc5], [6, 2]));
        assert!(swapped([0xffc5, 0x2145], [12, 4]));
        // and left alone while either order fits
        assert!(!swapped([0xffed, 0xffed], [2, 2]));
        assert!(!swapped([0xffff, 0xfffd], [1, 0]));
    }

    #[test]
    fn falls_are_stamped_once_each_and_a_new_match_starts_again() {
        let mut tally = Tally::default();
        // the reading begins with a guardian already down: no time for it
        assert!(tally.read([0xfffd, 0xffff], Some(250.0), Some([1, 0]), 0.0));
        assert_eq!(tally.falls(), &[Fall { side: 0, bit: 1, clock: None }]);
        assert!(!tally.read([0xfffd, 0xffff], Some(251.0), Some([1, 0]), 0.0));
        assert!(tally.read([0xffed, 0xffef], Some(300.5), Some([2, 1]), 0.0));
        assert_eq!(
            tally.falls()[1..],
            [Fall { side: 0, bit: 4, clock: Some(300.5) }, Fall { side: 1, bit: 4, clock: Some(300.5) }]
        );
        let message = tally.message(Some(301.0), [Some(TeamCounts { alive: 13, max: 15, flex: 1 }), None], None).unwrap();
        assert_eq!(message.run, 0);
        assert_eq!(message.sides[0], Side { team: 2, mask: 0xffed, alive: Some(13), max: Some(15), flex: Some(1) });
        assert_eq!(message.sides[1], Side { team: 3, mask: 0xffef, alive: None, max: None, flex: None });
        assert_eq!(message.falls.len(), 3);
        // the match ends: every bit is back, so the tally is another match's
        assert!(tally.read([0xffff, 0xffff], Some(0.0), None, 0.0));
        assert_eq!((tally.run(), tally.falls().len()), (1, 0));
        assert!(tally.read([0xffff, 0xfffd], Some(180.0), None, 0.0));
        assert_eq!(tally.falls(), &[Fall { side: 1, bit: 1, clock: Some(180.0) }]);
    }

    #[test]
    fn the_sides_swap_when_the_teams_counts_say_so_and_stay_swapped() {
        let mut tally = Tally::default();
        tally.read([0xffff, 0xffff], Some(10.0), Some([0, 0]), 0.0);
        assert_eq!(tally.teams(), [2, 3]);
        // the first mask loses five while team 3's object has lost six and team 2's none
        assert!(tally.read([0xefc5, 0xffff], Some(600.0), Some([0, 6]), 0.0));
        assert_eq!(tally.teams(), [3, 2]);
        let message = tally.message(Some(600.0), [Some(TeamCounts { alive: 15, max: 15, flex: 2 }), Some(TeamCounts { alive: 9, max: 15, flex: 0 })], None).unwrap();
        assert_eq!((message.sides[0].team, message.sides[0].alive), (3, Some(9)));
        assert_eq!((message.sides[1].team, message.sides[1].alive), (2, Some(15)));
        // a moment where either order fits does not swap it back
        tally.read([0xefc5, 0xffff], Some(601.0), None, 0.0);
        assert_eq!(tally.teams(), [3, 2]);
    }

    /// Match 154109771 (14 Dec 2026): team 3's bit 0 cleared as it killed the
    /// mid boss, with everything of its own the masks said standing.
    #[test]
    fn bit_0_is_not_a_fall_and_coming_back_is_not_another_match() {
        let mut tally = Tally::default();
        tally.read([0xee45, 0xfee5], Some(1200.0), None, 0.0);
        let before = tally.falls().len();
        assert!(!tally.read([0xee45, 0xfee4], Some(1238.0), None, 1.0));
        assert_eq!(tally.falls().len(), before);
        assert_eq!(tally.message(Some(1238.0), [None, None], None).unwrap().sides[1].mask, 0xfee5);
        assert!(!tally.read([0xee45, 0xfee5], Some(1420.0), None, 2.0));
        assert_eq!((tally.run(), tally.falls().len()), (0, before));
    }

    #[test]
    fn a_fall_seen_before_the_match_clock_is_known_gets_its_time_later() {
        let mut tally = Tally::default();
        tally.read([0xffff, 0xffff], None, None, 100.0);
        assert!(tally.read([0xfffd, 0xffff], None, None, 130.0));
        assert_eq!(tally.falls(), &[Fall { side: 0, bit: 1, clock: None }]);
        // the clock reads 400 forty seconds after the fall
        assert!(tally.read([0xfffd, 0xffff], Some(400.0), None, 170.0));
        assert_eq!(tally.falls(), &[Fall { side: 0, bit: 1, clock: Some(360.0) }]);
        assert!(!tally.read([0xfffd, 0xffff], Some(401.0), None, 171.0));
    }

    /// The two rifts of match 154109771 as the rules read (game times; the
    /// match began at 39.5): the first taken before the reading began.
    #[test]
    fn a_rift_is_told_opening_taken_and_faded() {
        let clock_at = |t: f32| t - 39.5;
        let mut tally = Tally::default();
        let idle = Rift { scored: Some((3, 780.875)), began: None, ends: None };
        assert!(tally.rift(idle, 1000.0, clock_at));
        assert!(!tally.rift(idle, 1001.0, clock_at));
        assert!(tally.rift(Rift { scored: None, began: Some(1235.47), ends: None }, 1236.0, clock_at));
        // its open spell began: no new event, but when it closes is news
        assert!(tally.rift(Rift { scored: None, began: Some(1260.34), ends: Some(1320.34) }, 1261.0, clock_at));
        assert!(tally.rift(Rift { scored: Some((2, 1292.91)), began: Some(1260.34), ends: Some(1320.34) }, 1293.0, clock_at));
        assert!(!tally.rift(Rift { scored: Some((2, 1292.91)), began: None, ends: None }, 1300.0, clock_at));
        let told: Vec<(RiftKind, Option<u8>, Option<f32>)> = tally.message(None, [None, None], None).unwrap_or_default().rifts.iter().map(|r| (r.kind, r.team, r.clock)).collect();
        assert_eq!(told, []);
        tally.read([0xffff, 0xffff], None, None, 0.0);
        let told: Vec<(RiftKind, Option<u8>, Option<f32>)> = tally.message(None, [None, None], None).unwrap().rifts.iter().map(|r| (r.kind, r.team, r.clock)).collect();
        assert_eq!(
            told,
            [
                (RiftKind::Secured, Some(3), Some(741.375)),
                (RiftKind::Opening, None, Some(1235.47 - 39.5)),
                (RiftKind::Secured, Some(2), Some(1292.91 - 39.5)),
            ]
        );
        // the next opens and goes with nobody taking it
        assert!(tally.rift(Rift { scored: None, began: Some(1700.0), ends: Some(1760.0) }, 1701.0, clock_at));
        assert!(tally.rift(Rift { scored: None, began: None, ends: None }, 1761.0, clock_at));
        let last = tally.message(None, [None, None], None).unwrap().rifts[3..].to_vec();
        assert_eq!(last[0], RiftEvent { kind: RiftKind::Opening, team: None, clock: None });
        assert_eq!(last[1], RiftEvent { kind: RiftKind::Faded, team: None, clock: Some(1761.0 - 39.5) });
        // a time left from another match is not this one's
        let mut next = Tally::default();
        assert!(!next.rift(Rift { scored: Some((2, 1292.91)), began: None, ends: None }, 45.0, clock_at));
    }

    /// When the open rift closes goes to the app while it is open and nobody
    /// has taken it: not in its warning, not once taken, not once gone.
    #[test]
    fn the_open_rift_says_when_it_closes() {
        let clock_at = |t: f32| t - 39.5;
        let mut tally = Tally::default();
        tally.read([0xffff, 0xffff], None, None, 0.0);
        let ends = |t: &Tally| t.message(None, [None, None], None).unwrap().rift_ends;
        tally.rift(Rift { scored: None, began: Some(1235.47), ends: None }, 1236.0, clock_at);
        assert_eq!(ends(&tally), None);
        assert!(tally.rift(Rift { scored: None, began: Some(1260.34), ends: Some(1320.34) }, 1261.0, clock_at));
        assert_eq!(ends(&tally), Some(1320.34 - 39.5));
        assert!(!tally.rift(Rift { scored: None, began: Some(1260.34), ends: Some(1320.34) }, 1262.0, clock_at));
        assert!(tally.rift(Rift { scored: Some((2, 1292.91)), began: Some(1260.34), ends: Some(1320.34) }, 1293.0, clock_at));
        assert_eq!(ends(&tally), None);
        tally.rift(Rift { scored: Some((2, 1292.91)), began: None, ends: None }, 1300.0, clock_at);
        tally.rift(Rift { scored: None, began: Some(1700.0), ends: Some(1760.0) }, 1701.0, clock_at);
        assert_eq!(ends(&tally), Some(1760.0 - 39.5));
        assert!(tally.rift(Rift { scored: None, began: None, ends: None }, 1761.0, clock_at));
        assert_eq!(ends(&tally), None);
        // a reader before this sent no such field: the app reads it as none
        let old: Structures = serde_json::from_str(r#"{"run":0,"clock":0.0,"sides":[{"team":2,"mask":0,"alive":null,"max":null,"flex":null},{"team":3,"mask":0,"alive":null,"max":null,"flex":null}],"falls":[]}"#).unwrap();
        assert_eq!(old.rift_ends, None);
    }

    #[test]
    fn a_buff_is_told_once_and_the_urn_when_it_is_let_go() {
        let clock_at = |t: f32| t - 39.5;
        let raw = |serial: u32, began: f32, lasts: f32| {
            let mut m = vec![0_u8; MODIFIER_BYTES];
            m[MODIFIER_SERIAL_AT..MODIFIER_SERIAL_AT + 4].copy_from_slice(&serial.to_le_bytes());
            m[MODIFIER_BEGAN_AT..MODIFIER_BEGAN_AT + 4].copy_from_slice(&began.to_le_bytes());
            m[MODIFIER_LASTS_AT..MODIFIER_LASTS_AT + 4].copy_from_slice(&lasts.to_le_bytes());
            m
        };
        // our hero's Survival buff as read: serial 8517, began 755.844, lasts 160
        let survival = held(1, BuffKind::Survival, &raw(8517, 755.844, 160.0)).unwrap();
        assert_eq!(held(1, BuffKind::Gun, &raw(1, 0.0, 160.0)), None, "freed memory is no buff");
        assert_eq!(held(1, BuffKind::Gun, &raw(1, 900.0, 1.0e9)), None);
        let mut tally = Tally::default();
        assert!(tally.buffs(&[1], &[survival], 800.0, clock_at));
        assert!(!tally.buffs(&[1], &[survival], 801.0, clock_at));
        assert!(!tally.buffs(&[1], &[], 916.0, clock_at), "a bridge buff running out is no event");
        let urn = held(4, BuffKind::Urn, &raw(9000, 950.0, -1.0)).unwrap();
        assert!(tally.buffs(&[1, 4], &[urn], 951.0, clock_at));
        assert!(!tally.buffs(&[1], &[], 960.0, clock_at), "a hero that did not read has not let go");
        assert!(tally.buffs(&[1, 4], &[], 975.0, clock_at));
        tally.read([0xffff, 0xffff], None, None, 0.0);
        assert_eq!(
            tally.message(None, [None, None], Some(1)).unwrap().buffs,
            [
                BuffEvent { who: 1, kind: BuffKind::Survival, clock: Some(755.844 - 39.5), lasts: 160.0 },
                BuffEvent { who: 4, kind: BuffKind::Urn, clock: Some(950.0 - 39.5), lasts: 0.0 },
                BuffEvent { who: 4, kind: BuffKind::UrnDown, clock: Some(975.0 - 39.5), lasts: 0.0 },
            ]
        );
        assert_eq!(modifiers(&[19_u64.to_le_bytes(), 0x0342_6d6b_5000_u64.to_le_bytes()].concat()), Some((19, 0x0342_6d6b_5000)));
        assert_eq!(modifiers(&[9000_u64.to_le_bytes(), 0x0342_6d6b_5000_u64.to_le_bytes()].concat()), None);
        assert_eq!(modifiers(&[3_u64.to_le_bytes(), 12_u64.to_le_bytes()].concat()), None);
    }

    #[test]
    fn the_message_is_short_json() {
        let mut tally = Tally::default();
        tally.read([0xffff, 0xffff], None, None, 0.0);
        tally.read([0xfffd, 0xffff], Some(182.5), None, 0.0);
        assert_eq!(
            serde_json::to_string(&tally.message(Some(183.0), [None, None], None).unwrap()).unwrap(),
            r#"{"run":0,"clock":183.0,"sides":[{"team":2,"mask":65533,"alive":null,"max":null,"flex":null},{"team":3,"mask":65535,"alive":null,"max":null,"flex":null}],"falls":[{"side":0,"bit":1,"clock":182.5}],"rifts":[],"buffs":[],"us":null}"#
        );
    }
}
