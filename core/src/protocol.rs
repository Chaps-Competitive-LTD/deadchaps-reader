//! What the reader program and the Companion app say to each other: one JSON
//! object a line, the app writing to the reader's stdin and reading its
//! stdout. The reader's log goes to stderr.
//!
//! The reader never uses the network. The one thing it needs from outside,
//! whether Valve's CDN has a replay's metadata file, it asks the app
//! ([`FromReader::AskValve`]), and the app answers ([`ToReader::Valve`]).

use crate::damage::Damage;
use crate::perf::Perf;
use crate::structures::Structures;
use crate::view::{EndedMatch, MemoryView};
use crate::watching::Watching;
use serde::{Deserialize, Serialize};

/// Bumped when a message changes shape; the app refuses a reader that
/// speaks another.
pub const PROTOCOL: u32 = 1;

/// How hard the reader works the PC, the player's choice: a high-end PC can
/// read the game as often as it likes, a low-end one needs it spaced out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Speed {
    /// High-end PCs: passes come as soon as they are asked for, with no
    /// pauses while reading and no background priority.
    Fast,
    /// Rests after a pass only when the pass was slow (over 30 s).
    #[default]
    Balanced,
    /// Low-end PCs: rests after any pass over 10 s, and pauses longer while
    /// reading. Sent as "light" by app 1.0.75, so that is still read.
    #[serde(alias = "light")]
    Slow,
}

/// From the app to the reader.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToReader {
    /// The player's own on/off setting for the reader.
    SetEnabled(bool),
    /// The DeadChaps site's kill switch, which applies to every install.
    SetAllowed(bool),
    /// The player's Steam account id, when the app knows it.
    Account(Option<String>),
    /// A match that ended without an end line in memory, identified instead
    /// by the Deadlock API's live match lookup.
    AddEnded(EndedMatch),
    /// The player's reading speed. A reader older than this message logs it
    /// as not understood and carries on.
    SetSpeed(Speed),
    /// The answer to [`FromReader::AskValve`].
    Valve { id: u64, has: bool },
    /// Whether the app shows the frame rate or ping anywhere: while true the
    /// reader sends [`FromReader::Perf`] once a second. A reader older than
    /// this message logs it as not understood and sends none.
    WantPerf(bool),
    /// Whether the app shows the hits we deal and take anywhere: while true
    /// the reader sends [`FromReader::Damage`] as hits land. A reader older
    /// than this message logs it as not understood and sends none.
    WantDamage(bool),
    /// Whether the app shows the objectives that stand and fall anywhere:
    /// while true the reader sends [`FromReader::Structures`] during a match
    /// each time one changes. A reader older than this message logs it as
    /// not understood and sends none.
    WantStructures(bool),
    /// Whether the app shows anything a spectated match can fill: while true
    /// the reader looks for a match watched without a seat and sends
    /// [`FromReader::Watching`] each time it changes. A reader older than
    /// this message logs it as not understood and sends none.
    WantWatching(bool),
    /// Close the game and exit. The reader exits when stdin closes too.
    Stop,
}

/// From the reader to the app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FromReader {
    /// The first line: what this reader is.
    Hello { version: String, protocol: u32 },
    /// The view, whole, each time it changes.
    View(Box<MemoryView>),
    /// A replay address found in the game's memory, sent once per address.
    Salts(String),
    /// Whether Valve's CDN has the metadata file at `url`, answered with
    /// [`ToReader::Valve`] and the same id.
    AskValve { id: u64, url: String },
    /// A frame rate and ping reading, once a second while the app asks
    /// ([`ToReader::WantPerf`]).
    Perf(Perf),
    /// Our damage totals by source and the hits since the last one, each
    /// time there are new hits while the app asks ([`ToReader::WantDamage`]).
    Damage(Damage),
    /// Both teams' objectives and every fall of the match, each time one
    /// changes while the app asks ([`ToReader::WantStructures`]).
    Structures(Structures),
    /// The match spectated and the player followed, each time either
    /// changes while the app asks ([`ToReader::WantWatching`]); None once no
    /// match is watched.
    Watching(Option<Box<Watching>>),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_one_short_json_object_each() {
        assert_eq!(serde_json::to_string(&ToReader::SetEnabled(true)).unwrap(), r#"{"set_enabled":true}"#);
        assert_eq!(serde_json::to_string(&ToReader::Stop).unwrap(), r#""stop""#);
        assert_eq!(serde_json::to_string(&ToReader::SetSpeed(Speed::Fast)).unwrap(), r#"{"set_speed":"fast"}"#);
        assert_eq!(serde_json::from_str::<ToReader>(r#"{"set_speed":"slow"}"#).unwrap(), ToReader::SetSpeed(Speed::Slow));
        assert_eq!(serde_json::from_str::<ToReader>(r#"{"set_speed":"light"}"#).unwrap(), ToReader::SetSpeed(Speed::Slow));
        assert_eq!(serde_json::to_string(&Speed::Slow).unwrap(), r#""slow""#);
        assert_eq!(serde_json::to_string(&ToReader::WantPerf(true)).unwrap(), r#"{"want_perf":true}"#);
        assert_eq!(serde_json::to_string(&ToReader::WantDamage(true)).unwrap(), r#"{"want_damage":true}"#);
        assert_eq!(serde_json::to_string(&ToReader::WantStructures(true)).unwrap(), r#"{"want_structures":true}"#);
        assert_eq!(serde_json::to_string(&ToReader::WantWatching(true)).unwrap(), r#"{"want_watching":true}"#);
        assert_eq!(serde_json::to_string(&FromReader::Watching(None)).unwrap(), r#"{"watching":null}"#);
        assert_eq!(
            serde_json::to_string(&FromReader::Watching(Some(Box::new(Watching { account_id: 7, players: Vec::new(), objectives: None })))).unwrap(),
            r#"{"watching":{"account_id":7,"players":[]}}"#
        );
        assert_eq!(
            serde_json::to_string(&FromReader::Structures(Structures::default())).unwrap(),
            r#"{"structures":{"run":0,"clock":0.0,"sides":[{"team":0,"mask":0,"alive":null,"max":null,"flex":null},{"team":0,"mask":0,"alive":null,"max":null,"flex":null}],"falls":[],"rifts":[],"buffs":[],"us":null}}"#
        );
        assert_eq!(
            serde_json::to_string(&FromReader::Damage(Damage { run: 2, clock: 2362.5, sources: Vec::new(), hits: Vec::new() })).unwrap(),
            r#"{"damage":{"run":2,"clock":2362.5,"sources":[],"hits":[]}}"#
        );
        assert_eq!(
            serde_json::to_string(&FromReader::Perf(Perf { fps: 255.5, worst_ms: 9.5, ping_ms: Some(13) })).unwrap(),
            r#"{"perf":{"fps":255.5,"worst_ms":9.5,"ping_ms":13}}"#
        );
        assert_eq!(
            serde_json::to_string(&ToReader::Valve { id: 3, has: false }).unwrap(),
            r#"{"valve":{"id":3,"has":false}}"#
        );
        assert_eq!(
            serde_json::to_string(&FromReader::Salts("http://replay1.valve.net/1422450/1_2.meta.bz2".into())).unwrap(),
            r#"{"salts":"http://replay1.valve.net/1422450/1_2.meta.bz2"}"#
        );
    }

    #[test]
    fn a_view_goes_there_and_back_whole() {
        let view = MemoryView { enabled: true, allowed: true, attached: true, steam_id: Some("1161088555".into()), ..MemoryView::default() };
        let line = serde_json::to_string(&FromReader::View(Box::new(view.clone()))).unwrap();
        assert_eq!(serde_json::from_str::<FromReader>(&line).unwrap(), FromReader::View(Box::new(view)));
    }

    #[test]
    fn our_ult_and_damage_cross_the_wire_in_us_live_only() {
        use crate::players::{MatchPlayer, Ult};
        use crate::view::UsLive;
        let us = MatchPlayer {
            account_id: 1,
            name: "x".into(),
            team: 2,
            slot: 0,
            hero_id: 13,
            level: 10,
            net_worth: 9000,
            kills: 3,
            deaths: 1,
            assists: 2,
            rank_badge: None,
            lane: None,
            entity_index: None,
            game_time: Some(600.0),
            is_us: true,
            ult: Some(Ult { trained: true, start_ms: 500_000, end_ms: 590_000 }),
            hero_damage: Some(12_345),
            own: None,
            statue_buffs: None,
            health: Some((180, 1_000)),
            hero_build: None,
        };
        let view = MemoryView {
            us_live: Some(UsLive { low_health: Some(18), up: Some((4, 5)), ..UsLive::of(&us, std::time::Duration::from_secs(1)) }),
            match_players: vec![us],
            ..MemoryView::default()
        };
        let line = serde_json::to_string(&FromReader::View(Box::new(view))).unwrap();
        let FromReader::View(back) = serde_json::from_str(&line).unwrap() else { panic!("a view") };
        // The player list still leaves them out (the site and the page get it).
        assert_eq!((back.match_players[0].ult, back.match_players[0].hero_damage, back.match_players[0].health), (None, None, None));
        assert!(!line.contains("\"health\""), "no player's health is sent");
        assert_eq!(
            back.us_live,
            Some(UsLive { ult: Some((500_000, 590_000)), hero_damage: Some(12_345), game_time: Some(600.0), every_ms: 1000, low_health: Some(18), up: Some((4, 5)) })
        );
        // An older reader's view, without it, still reads.
        let old: MemoryView = serde_json::from_str(r#"{"attached":true}"#).unwrap();
        assert_eq!(old.us_live, None);
    }
}
