//! Per-session mission state machine. Feeds on [`LogEvent`]s and emits
//! higher-level [`TrackerOutput`]s for Wikelo contracts.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::parser::{CompletionType, LogEvent};

/// Generator name of every Wikelo contract in DataForge.
pub const WIKELO_GENERATOR: &str = "TheCollector";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MissionState {
    pub mission_id: String,
    pub title: Option<String>,
    pub generator: Option<String>,
    pub debug_name: Option<String>,
    pub contract_id: Option<String>,
    pub accepted_at: Option<String>,
    pub linked_at: Option<String>,
    pub ended_at: Option<String>,
    pub completion: Option<CompletionType>,
    /// (objective_id, item_id, location_hash, state)
    pub objectives: Vec<(String, Option<String>, Option<u64>, String)>,
    /// GEID of the player who shared this mission with us (`<MissionShared>`). `None` for our
    /// own missions, and for a shared one whose share happened in an earlier session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_by: Option<String>,
}

impl MissionState {
    pub fn is_wikelo(&self) -> bool {
        self.generator.as_deref() == Some(WIKELO_GENERATOR)
            || self.debug_name.as_deref().is_some_and(|d| d.starts_with("TheColl"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum TrackerOutput {
    SessionStart { at: String, changelist: Option<String> },
    Identity { at: String, nickname: String, geid: String },
    ContractOffered { at: String, debug_name: String },
    HaulingOrderSeen { at: String, debug_name: String, item_id: String },
    /// A Wikelo mission was accepted and linked to its contract.
    MissionLinked { mission: MissionState },
    /// A requirement of an active Wikelo mission changed state (e.g. delivered).
    ObjectiveUpdated { mission: MissionState, objective_id: String, item_id: Option<String>, state: String },
    /// A mission ended (any completion type). Wikelo missions always; other missions
    /// once they were linked to a contract (generator + debug name known).
    MissionEnded { mission: MissionState },
    /// Blueprint notification, correlated to a recently completed Wikelo mission when possible.
    BlueprintReceived { at: String, name: String, mission_id: Option<String> },
    AtEmporium { at: String, location_class: String },
    /// Where the player's local inventory is (`Stanton2_Orison`, `RR_CRU_LEO`; a dataset
    /// `Location` id). Sent every time the game logs it, repeats included.
    AtLocation { at: String, location_class: String },
    /// A completed (`Result[Succeed]`) inventory move, one per item class. `at` is the time of
    /// the completion; `source`/`target` are the inventories of the queued request
    /// (`<playerId>:Location:<n>`, `<id>:Container:0` or `INVALID`). The fields after `target`
    /// are newer and only serialized when present, so servers that predate them still accept
    /// the event: `request` is the game's request number (unique only among nearby lines),
    /// `amount` the quantity moved (absent for a "move all", 1 for a Store), `location` the
    /// `Location` id (`Stanton2_Orison`) when either side is a location inventory and the
    /// place is known, `move_all` true for a "move all", which sends one event per class.
    ItemMoved {
        at: String,
        move_type: String,
        item_class: String,
        source: String,
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        amount: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        location: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        move_all: bool,
    },
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Whether an inventory id (`<playerId>:Location:<n>`) is a station/location inventory.
pub fn is_location_inventory(inventory: &str) -> bool {
    inventory.contains(":Location:")
}

/// Most moves held at once while waiting for their completion line; past this the oldest goes.
const PENDING_MOVES_MAX: usize = 64;

/// A move seen in `<Add Inventory Management Move>`, held until its completion line.
#[derive(Debug, Clone)]
struct PendingMove {
    /// Order of arrival, to drop the oldest when too many are held.
    seq: u64,
    move_type: String,
    item_classes: Vec<String>,
    move_all: bool,
    /// From the queued line: (source, target, amount). `None` until it arrives.
    queued: Option<(String, String, Option<u64>)>,
}

#[derive(Debug, Default)]
pub struct MissionTracker {
    missions: HashMap<String, MissionState>,
    /// Moves waiting for their completion line, by request number.
    pending_moves: HashMap<u64, PendingMove>,
    pending_seq: u64,
    /// The last place whose location inventory the game opened (`<RequestLocationInventory>`);
    /// the player can only use the inventory of where they are, so it names any `:Location:`
    /// inventory of a later move.
    pub location: Option<String>,
    pub changelist: Option<String>,
    pub nickname: Option<String>,
    /// Our own GEID, from the login line.
    pub geid: Option<String>,
    /// Most recent Wikelo completion: (mission_id, at)
    last_complete: Option<(String, String)>,
}

impl MissionTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget per-session state (missions, held moves, the last location), keep identity.
    pub fn reset_session(&mut self) {
        self.missions.clear();
        self.last_complete = None;
        self.pending_moves.clear();
        self.location = None;
    }

    /// Holds a move until its completion line; a request number already held is a reuse
    /// (the numbers restart), so the older move is dropped.
    fn hold_move(&mut self, request: u64, mut mv: PendingMove) {
        if !self.pending_moves.contains_key(&request) && self.pending_moves.len() >= PENDING_MOVES_MAX
            && let Some(oldest) = self.pending_moves.iter().min_by_key(|(_, m)| m.seq).map(|(r, _)| *r)
        {
            self.pending_moves.remove(&oldest);
        }
        self.pending_seq += 1;
        mv.seq = self.pending_seq;
        self.pending_moves.insert(request, mv);
    }

    pub fn active_wikelo(&self) -> Vec<&MissionState> {
        let mut v: Vec<&MissionState> = self.missions.values().filter(|m| m.is_wikelo() && m.ended_at.is_none()).collect();
        v.sort_by(|a, b| a.accepted_at.cmp(&b.accepted_at));
        v
    }

    pub fn apply(&mut self, ev: LogEvent) -> Vec<TrackerOutput> {
        let mut out = Vec::new();
        match ev {
            LogEvent::SessionStart { at, changelist } => {
                self.reset_session();
                if changelist.is_some() {
                    self.changelist = changelist.clone();
                }
                out.push(TrackerOutput::SessionStart { at, changelist });
            }
            LogEvent::Identity { at, nickname, geid } => {
                self.nickname = Some(nickname.clone());
                self.geid = Some(geid.clone());
                out.push(TrackerOutput::Identity { at, nickname, geid });
            }
            LogEvent::MissionShared { mission_id, owner_id, .. } => {
                // Only other players' shares reach our log; should our own ever show up, the
                // mission is still ours.
                if self.geid.as_deref() != Some(owner_id.as_str()) {
                    let m = self.missions.entry(mission_id.clone()).or_insert_with(|| MissionState { mission_id, ..Default::default() });
                    m.shared_by.get_or_insert(owner_id);
                }
            }
            LogEvent::ContractOffered { at, debug_name, .. } => {
                out.push(TrackerOutput::ContractOffered { at, debug_name });
            }
            LogEvent::HaulingOrderSeen { at, debug_name, item_id, .. } => {
                out.push(TrackerOutput::HaulingOrderSeen { at, debug_name, item_id });
            }
            LogEvent::MissionAccepted { at, mission_id, title } => {
                let m = self.missions.entry(mission_id.clone()).or_insert_with(|| MissionState { mission_id, ..Default::default() });
                if m.accepted_at.is_none() {
                    m.accepted_at = Some(at);
                }
                m.title.get_or_insert(title);
                // Already linked (marker came first)?
                if m.is_wikelo() && m.linked_at.is_some() && m.ended_at.is_none() {
                    out.push(TrackerOutput::MissionLinked { mission: m.clone() });
                }
            }
            LogEvent::MissionMarker { at, mission_id, generator, debug_name, contract_id, objective_id, item_id, location_hash } => {
                let m = self.missions.entry(mission_id.clone()).or_insert_with(|| MissionState { mission_id, ..Default::default() });
                let was_linked = m.linked_at.is_some();
                m.generator.get_or_insert(generator);
                m.debug_name.get_or_insert(debug_name);
                if contract_id.is_some() {
                    m.contract_id = contract_id;
                }
                if let Some(obj) = objective_id
                    && !m.objectives.iter().any(|(o, ..)| *o == obj)
                {
                    m.objectives.push((obj, item_id, location_hash, "ACTIVE".into()));
                }
                if m.linked_at.is_none() {
                    m.linked_at = Some(at);
                }
                if !was_linked && m.is_wikelo() && m.ended_at.is_none() {
                    out.push(TrackerOutput::MissionLinked { mission: m.clone() });
                }
            }
            LogEvent::ObjectiveState { at: _, mission_id, objective_id, state, item_id, location_hash } => {
                if let Some(m) = self.missions.get_mut(&mission_id) {
                    match m.objectives.iter_mut().find(|(o, ..)| *o == objective_id) {
                        Some(entry) => {
                            entry.3 = state.clone();
                            if entry.1.is_none() {
                                entry.1 = item_id.clone();
                            }
                            if entry.2.is_none() {
                                entry.2 = location_hash;
                            }
                        }
                        None => m.objectives.push((objective_id.clone(), item_id.clone(), location_hash, state.clone())),
                    }
                    if m.is_wikelo() {
                        out.push(TrackerOutput::ObjectiveUpdated { mission: m.clone(), objective_id, item_id, state });
                    }
                }
            }
            LogEvent::EndMission { at, mission_id, nickname, completion, .. } => {
                if self.nickname.is_none() && !nickname.is_empty() {
                    self.nickname = Some(nickname);
                }
                if let Some(m) = self.missions.get_mut(&mission_id) {
                    if m.ended_at.is_some() {
                        return out; // duplicate end line
                    }
                    m.ended_at = Some(at.clone());
                    m.completion = Some(completion.clone());
                    if m.is_wikelo() && completion.is_complete() {
                        self.last_complete = Some((mission_id.clone(), at));
                    }
                    // Every linked mission reports its end: other contract givers pay items
                    // the tracker cares about (scrip), and the server decides what to do.
                    if m.is_wikelo() || m.linked_at.is_some() {
                        out.push(TrackerOutput::MissionEnded { mission: m.clone() });
                    }
                }
            }
            LogEvent::BlueprintReceived { at, name } => {
                let mission_id = self
                    .last_complete
                    .as_ref()
                    .filter(|(_, when)| within_seconds(when, &at, 120))
                    .map(|(id, _)| id.clone());
                out.push(TrackerOutput::BlueprintReceived { at, name, mission_id });
            }
            LogEvent::AtEmporium { at, location_class, .. } => {
                // Normally `parse_all` already gave the AtLocation; a caller of `parse` alone
                // still gets the place remembered.
                self.location = Some(location_class.clone());
                out.push(TrackerOutput::AtEmporium { at, location_class });
            }
            LogEvent::AtLocation { at, location_class } => {
                self.location = Some(location_class.clone());
                out.push(TrackerOutput::AtLocation { at, location_class });
            }
            LogEvent::ItemMoved { request, move_type, item_classes, move_all, .. } => {
                // A query moves nothing (the parser already drops it: it names no class).
                if move_type != "QueryInventory" {
                    self.hold_move(request, PendingMove { seq: 0, move_type, item_classes, move_all, queued: None });
                }
            }
            LogEvent::MoveQueued { request, move_type, source, target, source_class, amount, .. } => {
                // Only the queued line of a held move counts: the same number of another kind
                // of request (the freight elevator counts on its own) is not about it.
                if let Some(m) = self.pending_moves.get_mut(&request)
                    && m.move_type == move_type
                    && m.queued.is_none()
                    && (m.move_all || source_class.as_ref().is_none_or(|c| m.item_classes.contains(c)))
                {
                    let amount = if m.move_all {
                        None
                    } else if move_type == "Store" {
                        // A Store puts away the one entity in hand (`Source[NULL] amount[0]`).
                        Some(1)
                    } else {
                        Some(amount).filter(|a| *a > 0 && source_class.is_some())
                    };
                    m.queued = Some((source, target, amount));
                }
            }
            LogEvent::MoveCompleted { at, request, move_type, result } => {
                if self.pending_moves.get(&request).is_some_and(|m| m.move_type == move_type)
                    && let Some(m) = self.pending_moves.remove(&request)
                    && result == "Succeed"
                    && let Some((source, target, amount)) = m.queued
                {
                    let location = if is_location_inventory(&source) || is_location_inventory(&target) { self.location.clone() } else { None };
                    for item_class in m.item_classes {
                        out.push(TrackerOutput::ItemMoved {
                            at: at.clone(),
                            move_type: move_type.clone(),
                            item_class,
                            source: source.clone(),
                            target: target.clone(),
                            request: Some(request),
                            amount,
                            location: location.clone(),
                            move_all: m.move_all,
                        });
                    }
                }
            }
        }
        out
    }
}

/// True when `later` is within `secs` seconds after `earlier` (both RFC 3339).
fn within_seconds(earlier: &str, later: &str, secs: i64) -> bool {
    let fmt = &time::format_description::well_known::Rfc3339;
    match (time::OffsetDateTime::parse(earlier, fmt), time::OffsetDateTime::parse(later, fmt)) {
        (Ok(a), Ok(b)) => {
            let d = (b - a).whole_seconds();
            (0..=secs).contains(&d)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::LineParser;

    fn feed<S: AsRef<str>>(lines: &[S]) -> Vec<TrackerOutput> {
        let p = LineParser::new();
        let mut t = MissionTracker::new();
        let mut out = Vec::new();
        for l in lines {
            for ev in p.parse_all(l.as_ref()) {
                out.extend(t.apply(ev));
            }
        }
        out
    }

    // Inventory lines in the shapes of LIVE 4.10.201 (made-up player and ids).
    const STATION: &str = "123456789012:Location:1105811199";
    const BACKPACK: &str = "900000000001:Container:0";

    fn at_orison(ts: &str) -> String {
        format!("<{ts}> [Notice] <RequestLocationInventory> Player[TestPilot] requested inventory for Location[Stanton2_Orison] [Team_CoreGameplayFeatures][Inventory]")
    }

    fn add(ts: &str, n: u64, ty: &str, src: &str, dst: &str, class: &str) -> String {
        format!("<{ts}> [Notice] <Add Inventory Management Move> New Request[{n}] Player[TestPilot] Type[{ty}] SourceInventory[{src}] TargetInventory[{dst}] ItemClass[{class}] StoredEntity[NULL] LocallyDetached[No] LocalAttached[NULL, ] PendingMoves[1, ] Caller[CSCLocalPlayerPersonalThoughtComponent::OnInventoryMoveItemOntoUnoccupiedPosition] [Team_CoreGameplayFeatures][Inventory]")
    }

    #[allow(clippy::too_many_arguments)]
    fn queued(ts: &str, n: u64, ty: &str, src: &str, dst: &str, class: &str, amount: u64, item: &str) -> String {
        format!("<{ts}> [Notice] <Inventory Mgmt Request Queued> Queued Request[{n}] Type[{ty}] for 'TestPilot' [123456789012] Source Inventory[{src}] Target Inventory[{dst}]. Source[{class}] amount[{amount}] rank[amsnfbkcxmhxn]. Target[NULL] amount[0] rank[amsvfhbcmmupu]. Item[{item}] action[None]. RequestInProgress[0] CurrentProcess[] [Team_CoreGameplayFeatures][Inventory]")
    }

    fn complete(ts: &str, n: u64, ty: &str, result: &str) -> String {
        format!("<{ts}> [Notice] <Player Inventory Request Complete> Request[{n}] for 'TestPilot' [123456789012] Type[{ty}] Result[{result}] Item[0] CanLockQueue[Yes]. [Team_CoreGameplayFeatures][Inventory]")
    }

    fn moves(out: &[TrackerOutput]) -> Vec<&TrackerOutput> {
        out.iter().filter(|o| matches!(o, TrackerOutput::ItemMoved { .. })).collect()
    }

    const FAVOUR: &str = "Carryable_1H_CY_banu_favour_Wikelo";

    #[test]
    fn a_completed_move_carries_amount_and_location() {
        let out = feed(&[
            at_orison("2026-12-03T17:03:40.000Z"),
            add("2026-12-03T17:03:42.346Z", 15, "Move", STATION, BACKPACK, FAVOUR),
            queued("2026-12-03T17:03:42.348Z", 15, "Move", STATION, BACKPACK, FAVOUR, 24, "NONE"),
            complete("2026-12-03T17:03:42.841Z", 15, "Move", "Succeed"),
        ]);
        let m = moves(&out);
        assert_eq!(
            m,
            vec![&TrackerOutput::ItemMoved {
                at: "2026-12-03T17:03:42.841Z".into(),
                move_type: "Move".into(),
                item_class: FAVOUR.into(),
                source: STATION.into(),
                target: BACKPACK.into(),
                request: Some(15),
                amount: Some(24),
                location: Some("Stanton2_Orison".into()),
                move_all: false,
            }]
        );
        assert_eq!(
            serde_json::to_string(m[0]).unwrap(),
            r#"{"kind":"itemMoved","at":"2026-12-03T17:03:42.841Z","move_type":"Move","item_class":"Carryable_1H_CY_banu_favour_Wikelo","source":"123456789012:Location:1105811199","target":"900000000001:Container:0","request":15,"amount":24,"location":"Stanton2_Orison"}"#
        );
    }

    #[test]
    fn old_and_new_shapes_of_the_event_deserialize() {
        // What an older watcher sent still reads, the new fields left empty.
        let old: TrackerOutput = serde_json::from_str(r#"{"kind":"itemMoved","at":"t","move_type":"Move","item_class":"x","source":"a","target":"b"}"#).unwrap();
        assert!(matches!(old, TrackerOutput::ItemMoved { request: None, amount: None, location: None, move_all: false, .. }));
        let new = TrackerOutput::ItemMoved {
            at: "t".into(),
            move_type: "Move".into(),
            item_class: "x".into(),
            source: "a".into(),
            target: "b".into(),
            request: Some(3),
            amount: None,
            location: Some("Stanton2_Orison".into()),
            move_all: true,
        };
        assert_eq!(serde_json::from_str::<TrackerOutput>(&serde_json::to_string(&new).unwrap()).unwrap(), new);
    }

    #[test]
    fn split_takes_its_inventories_from_the_queued_line() {
        // The Add line says TargetInventory[INVALID]; the queued one, Location -> Location.
        let out = feed(&[
            at_orison("2026-12-03T17:03:50.000Z"),
            add("2026-12-03T17:03:51.370Z", 19, "Split", STATION, "INVALID", FAVOUR),
            queued("2026-12-03T17:03:51.373Z", 19, "Split", STATION, STATION, FAVOUR, 1, "NONE"),
            complete("2026-12-03T17:03:51.902Z", 19, "Split", "Succeed"),
        ]);
        match moves(&out)[..] {
            [TrackerOutput::ItemMoved { move_type, source, target, amount, location, move_all, .. }] => {
                assert_eq!(move_type, "Split");
                assert_eq!((source.as_str(), target.as_str()), (STATION, STATION));
                assert_eq!(*amount, Some(1));
                assert_eq!(location.as_deref(), Some("Stanton2_Orison"));
                assert!(!move_all);
            }
            ref o => panic!("{o:?}"),
        }
    }

    #[test]
    fn stack_inside_the_backpack_has_no_location() {
        let out = feed(&[
            at_orison("2026-12-03T17:04:00.000Z"),
            add("2026-12-03T17:04:01.331Z", 24, "Stack", BACKPACK, BACKPACK, FAVOUR),
            queued("2026-12-03T17:04:01.333Z", 24, "Stack", BACKPACK, BACKPACK, FAVOUR, 22, "NONE"),
            complete("2026-12-03T17:04:01.867Z", 24, "Stack", "Succeed"),
        ]);
        match moves(&out)[..] {
            [TrackerOutput::ItemMoved { move_type, amount, location, .. }] => {
                assert_eq!(move_type, "Stack");
                assert_eq!(*amount, Some(22));
                assert_eq!(*location, None, "no side is a location inventory");
            }
            ref o => panic!("{o:?}"),
        }
    }

    #[test]
    fn store_from_hand_moves_one() {
        let bottle = "Drink_bottle_cruz_01_lux_a";
        let out = feed(&[
            add("2026-12-03T18:27:24.515Z", 88, "Store", "INVALID", "INVALID", bottle),
            queued("2026-12-03T18:27:24.517Z", 88, "Store", "INVALID", BACKPACK, "NULL", 0, "Drink_bottle_cruz_01_lux_a_968863751364"),
            complete("2026-12-03T18:27:25.023Z", 88, "Store", "Succeed"),
        ]);
        let m = moves(&out);
        assert_eq!(m.len(), 1, "{out:?}");
        assert_eq!(
            serde_json::to_string(m[0]).unwrap(),
            r#"{"kind":"itemMoved","at":"2026-12-03T18:27:25.023Z","move_type":"Store","item_class":"Drink_bottle_cruz_01_lux_a","source":"INVALID","target":"900000000001:Container:0","request":88,"amount":1}"#
        );
    }

    #[test]
    fn move_all_gives_one_event_per_class_without_amount() {
        let list = format!("[Drink_bottle_cruz_01_lux_a] [{FAVOUR}] ");
        let out = feed(&[
            at_orison("2026-12-03T17:03:46.000Z"),
            add("2026-12-03T17:03:47.152Z", 18, "Move", BACKPACK, STATION, &list),
            queued("2026-12-03T17:03:47.154Z", 18, "Move", BACKPACK, STATION, "NULL", 0, "NONE"),
            complete("2026-12-03T17:03:47.722Z", 18, "Move", "Succeed"),
        ]);
        let m = moves(&out);
        let classes: Vec<&str> = m.iter().map(|o| match o {
            TrackerOutput::ItemMoved { item_class, amount: None, move_all: true, .. } => item_class.as_str(),
            o => panic!("{o:?}"),
        }).collect();
        assert_eq!(classes, vec!["Drink_bottle_cruz_01_lux_a", FAVOUR]);
        assert_eq!(
            serde_json::to_string(m[0]).unwrap(),
            r#"{"kind":"itemMoved","at":"2026-12-03T17:03:47.722Z","move_type":"Move","item_class":"Drink_bottle_cruz_01_lux_a","source":"900000000001:Container:0","target":"123456789012:Location:1105811199","request":18,"location":"Stanton2_Orison","move_all":true}"#
        );
    }

    #[test]
    fn queries_move_nothing_and_leave_held_moves_alone() {
        let out = feed(&[
            "<2026-12-03T17:11:12.766Z> [Notice] <Add Inventory Management Move> New Request[31] Player[TestPilot] Type[QueryInventory] SourceInventory[900000000001:Container:0] TargetInventory[INVALID] ItemClass[] StoredEntity[NULL] LocallyDetached[No] LocalAttached[NULL, ] PendingMoves[1, ] Caller[CSCLocalPlayerPersonalThoughtComponent::RequestInventoryData] [Team_CoreGameplayFeatures][Inventory]".to_string(),
            queued("2026-12-03T17:11:12.768Z", 31, "QueryInventory", BACKPACK, "INVALID", "NULL", 0, "NONE"),
            complete("2026-12-03T17:11:13.109Z", 31, "QueryInventory", "Succeed"),
            // A held move, then the freight elevator's own request 5 (a query) in between.
            add("2026-12-03T17:45:13.000Z", 5, "Move", BACKPACK, STATION, FAVOUR),
            queued("2026-12-03T17:45:13.403Z", 5, "QueryInventory", STATION, "INVALID", "NULL", 0, "NONE"),
            queued("2026-12-03T17:45:13.404Z", 5, "Move", BACKPACK, STATION, FAVOUR, 3, "NONE"),
            complete("2026-12-03T17:45:13.986Z", 5, "QueryInventory", "Succeed"),
            complete("2026-12-03T17:45:14.100Z", 5, "Move", "Succeed"),
        ]);
        match moves(&out)[..] {
            [TrackerOutput::ItemMoved { request, amount, location, .. }] => {
                assert_eq!((*request, *amount), (Some(5), Some(3)));
                assert_eq!(*location, None, "no location line was seen");
            }
            ref o => panic!("{o:?}"),
        }
    }

    #[test]
    fn failed_or_unfinished_moves_are_not_sent() {
        let out = feed(&[
            at_orison("2026-12-03T17:00:00.000Z"),
            // Failed.
            add("2026-12-03T17:00:01.000Z", 40, "Move", STATION, BACKPACK, FAVOUR),
            queued("2026-12-03T17:00:01.002Z", 40, "Move", STATION, BACKPACK, FAVOUR, 24, "NONE"),
            complete("2026-12-03T17:00:01.500Z", 40, "Move", "Fail"),
            // Never completed before the session ended; its completion after the new session
            // start is not about it.
            add("2026-12-03T17:00:02.000Z", 41, "Move", STATION, BACKPACK, FAVOUR),
            queued("2026-12-03T17:00:02.002Z", 41, "Move", STATION, BACKPACK, FAVOUR, 24, "NONE"),
            "<2026-12-03T18:00:00.000Z> BackupNameAttachment=\" Build(12913470) 13 Oct 26 (18 33 55)\"  -- used by backup system".to_string(),
            complete("2026-12-03T18:00:01.000Z", 41, "Move", "Succeed"),
            // Never queued: no inventories or amount to trust.
            add("2026-12-03T18:00:02.000Z", 42, "Move", STATION, BACKPACK, FAVOUR),
            complete("2026-12-03T18:00:02.500Z", 42, "Move", "Succeed"),
            // A completion repeated after the move was sent is not sent again.
            add("2026-12-03T18:00:03.000Z", 43, "Move", STATION, BACKPACK, FAVOUR),
            queued("2026-12-03T18:00:03.002Z", 43, "Move", STATION, BACKPACK, FAVOUR, 2, "NONE"),
            complete("2026-12-03T18:00:03.500Z", 43, "Move", "Succeed"),
            complete("2026-12-03T18:00:03.600Z", 43, "Move", "Succeed"),
        ]);
        match moves(&out)[..] {
            [TrackerOutput::ItemMoved { request, amount, location, .. }] => {
                assert_eq!((*request, *amount), (Some(43), Some(2)));
                assert_eq!(*location, None, "the session reset forgot the place");
            }
            ref o => panic!("{o:?}"),
        }
    }

    #[test]
    fn a_reused_request_number_drops_the_older_move() {
        let bottle = "Drink_bottle_cruz_01_lux_a";
        let out = feed(&[
            at_orison("2026-12-03T17:00:00.000Z"),
            add("2026-12-03T17:00:01.000Z", 1, "Move", STATION, BACKPACK, FAVOUR),
            queued("2026-12-03T17:00:01.002Z", 1, "Move", STATION, BACKPACK, FAVOUR, 24, "NONE"),
            // Request 1 again (the numbers restarted): the first one never completes.
            add("2026-12-03T17:05:00.000Z", 1, "Move", BACKPACK, STATION, bottle),
            // A queued line naming another class is not this move's.
            queued("2026-12-03T17:05:00.001Z", 1, "Move", STATION, BACKPACK, FAVOUR, 24, "NONE"),
            queued("2026-12-03T17:05:00.002Z", 1, "Move", BACKPACK, STATION, bottle, 4, "NONE"),
            complete("2026-12-03T17:05:00.500Z", 1, "Move", "Succeed"),
        ]);
        match moves(&out)[..] {
            [TrackerOutput::ItemMoved { item_class, source, amount, .. }] => {
                assert_eq!(item_class, bottle);
                assert_eq!(source, BACKPACK);
                assert_eq!(*amount, Some(4));
            }
            ref o => panic!("{o:?}"),
        }
    }

    #[test]
    fn held_moves_are_bounded() {
        let p = LineParser::new();
        let mut t = MissionTracker::new();
        for n in 0..(PENDING_MOVES_MAX as u64 + 10) {
            t.apply(p.parse(&add("2026-12-03T17:00:01.000Z", n, "Move", STATION, BACKPACK, FAVOUR)).unwrap());
        }
        assert_eq!(t.pending_moves.len(), PENDING_MOVES_MAX);
        assert!(!t.pending_moves.contains_key(&0), "the oldest went first");
    }

    #[test]
    fn locations_pass_through_repeats_included() {
        let city = "<2026-11-15T14:19:28.590Z> [Notice] <RequestLocationInventory> Player[TestPilot] requested inventory for Location[Stanton2_Orison] [Team_CoreGameplayFeatures][Inventory]";
        let emporium = "<2026-11-15T14:30:00.000Z> [Notice] <RequestLocationInventory> Player[TestPilot] requested inventory for Location[TheCollectorAsteroid_Stanton2] [Team_CoreGameplayFeatures][Inventory]";
        let out = feed(&[city, city, emporium]);
        let loc = |at: &str, class: &str| TrackerOutput::AtLocation { at: at.into(), location_class: class.into() };
        assert_eq!(
            out,
            vec![
                loc("2026-11-15T14:19:28.590Z", "Stanton2_Orison"),
                loc("2026-11-15T14:19:28.590Z", "Stanton2_Orison"),
                loc("2026-11-15T14:30:00.000Z", "TheCollectorAsteroid_Stanton2"),
                TrackerOutput::AtEmporium { at: "2026-11-15T14:30:00.000Z".into(), location_class: "TheCollectorAsteroid_Stanton2".into() },
            ]
        );
        assert_eq!(
            serde_json::to_string(&out[0]).unwrap(),
            r#"{"kind":"atLocation","at":"2026-11-15T14:19:28.590Z","location_class":"Stanton2_Orison"}"#
        );
    }

    #[test]
    fn accept_link_complete_flow() {
        let out = feed(&[
            "<2026-10-12T18:44:30.000Z> [Notice] <SHUDEvent_OnNotification> Added notification \"Contract Accepted:  Want Polaris? Need something special.: \" [1] to queue. New queue size: 1, MissionId: [a0000000-0000-4000-8000-000000000001], ObjectiveId: [] [Team_CoreGameplayFeatures][Missions][Comms]",
            "<2026-10-12T18:44:32.784Z> [Notice] <CLocalMissionPhaseMarker::CreateMarker> Creating objective marker: missionId [a0000000-0000-4000-8000-000000000001], generator name [TheCollector], contract [TheCollector_Favours_PolarisParts], contractDefinitionId[82a0d506-def3-4ab5-b0e0-8833c7102f34], objectiveId [dropoff_f94ac2dc_0], markerEntityId [1], zoneHostId [1], position [x: 0, y: 0, z: 0] [Team_MissionFeatures][Missions]",
            "<2026-10-12T18:44:32.785Z> [Notice] <CLocalMissionPhaseMarker::CreateMarker> Creating objective marker: missionId [a0000000-0000-4000-8000-000000000001], generator name [TheCollector], contract [TheCollector_Favours_PolarisParts], contractDefinitionId[82a0d506-def3-4ab5-b0e0-8833c7102f34], objectiveId [dropoff_f94ac2dc_0], markerEntityId [2], zoneHostId [1], position [x: 0, y: 0, z: 0] [Team_MissionFeatures][Missions]",
            "<2026-10-12T18:46:46.724Z> [Notice] <EndMission> Ending mission for player. MissionId[a0000000-0000-4000-8000-000000000001] Player[TestPilot] PlayerId[123456789012] CompletionType[Complete] Reason[Mission Ended] [Team_MissionFeatures][Missions]",
            "<2026-10-12T18:46:46.724Z> [Notice] <EndMission> Ending mission for player. MissionId[a0000000-0000-4000-8000-000000000001] Player[TestPilot] PlayerId[123456789012] CompletionType[Complete] Reason[Mission Ended] [Team_MissionFeatures][Missions]",
            "<2026-10-12T18:46:50.000Z> [Notice] <SHUDEvent_OnNotification> Added notification \"Received Blueprint: Something: \" [2] to queue. New queue size: 1, MissionId: [00000000-0000-0000-0000-000000000000], ObjectiveId: [] [Team_CoreGameplayFeatures][Missions][Comms]",
        ]);
        assert_eq!(out.len(), 3, "{out:?}");
        match &out[0] {
            TrackerOutput::MissionLinked { mission } => {
                assert_eq!(mission.title.as_deref(), Some("Want Polaris? Need something special."));
                assert_eq!(mission.contract_id.as_deref(), Some("82a0d506-def3-4ab5-b0e0-8833c7102f34"));
                assert_eq!(mission.accepted_at.as_deref(), Some("2026-10-12T18:44:30.000Z"));
            }
            o => panic!("{o:?}"),
        }
        match &out[1] {
            TrackerOutput::MissionEnded { mission } => {
                assert_eq!(mission.completion, Some(CompletionType::Complete));
                assert_eq!(mission.ended_at.as_deref(), Some("2026-10-12T18:46:46.724Z"));
            }
            o => panic!("{o:?}"),
        }
        match &out[2] {
            TrackerOutput::BlueprintReceived { mission_id, .. } => {
                assert_eq!(mission_id.as_deref(), Some("a0000000-0000-4000-8000-000000000001"));
            }
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn non_wikelo_missions_only_report_their_end() {
        let out = feed(&[
            "<2026-10-12T17:50:15.036Z> [Notice] <SHUDEvent_OnNotification> Added notification \"Contract Accepted:  RSI Disc. Month: Important Supply Haul: \" [25] to queue. New queue size: 2, MissionId: [a0000000-0000-4000-8000-000000000002], ObjectiveId: [] [Team_CoreGameplayFeatures][Missions][Comms]",
            "<2026-10-12T17:50:16.000Z> [Notice] <CLocalMissionPhaseMarker::CreateMarker> Creating objective marker: missionId [a0000000-0000-4000-8000-000000000002], generator name [RSI_Discovery], contract [RSI_Disc_Haul], contractDefinitionId[11111111-1111-1111-1111-111111111111], objectiveId [x], markerEntityId [1], zoneHostId [1], position [x: 0, y: 0, z: 0] [Team_MissionFeatures][Missions]",
            "<2026-10-12T21:46:30.460Z> [Notice] <EndMission> Ending mission for player. MissionId[a0000000-0000-4000-8000-000000000002] Player[TestPilot] PlayerId[123456789012] CompletionType[Complete] Reason[Mission Ended] [Team_MissionFeatures][Missions]",
        ]);
        assert_eq!(out.len(), 1, "{out:?}");
        match &out[0] {
            TrackerOutput::MissionEnded { mission } => {
                assert_eq!(mission.generator.as_deref(), Some("RSI_Discovery"));
                assert!(!mission.is_wikelo());
                assert!(mission.completion.as_ref().unwrap().is_complete());
            }
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn shared_missions_carry_their_owner() {
        // A mission another player shared: the share push comes first, then the same "Contract
        // Accepted" notification our own missions show.
        let out = feed(&[
            "<2026-10-12T17:49:00.000Z> [Notice] <AccountLoginCharacterStatus_Character> Character: createdAt 1 - updatedAt 2 - geid 123456789012 - accountId 1 - name TestPilot - state STATE_CURRENT nickname=\"TestPilot\" playerGEID=123456789012 [Team_GameServices][Login]",
            "<2026-10-12T17:50:09.311Z> [Notice] <MissionShared> Received share push message: ownerId[210987654321] - missionId[a0000000-0000-4000-8000-000000000002] [Team_GameServices][Missions]",
            "<2026-10-12T17:50:15.036Z> [Notice] <SHUDEvent_OnNotification> Added notification \"Contract Accepted:  RSI Disc. Month: Important Supply Haul: \" [25] to queue. New queue size: 2, MissionId: [a0000000-0000-4000-8000-000000000002], ObjectiveId: [] [Team_CoreGameplayFeatures][Missions][Comms]",
            "<2026-10-12T17:50:16.000Z> [Notice] <CLocalMissionPhaseMarker::CreateMarker> Creating objective marker: missionId [a0000000-0000-4000-8000-000000000002], generator name [RSI_Discovery], contract [RSI_Discovery_Haul_0], contractDefinitionId[11111111-2222-3333-4444-555555555555], objectiveId [x], markerEntityId [1], zoneHostId [1], position [x: 0, y: 0, z: 0] [Team_MissionFeatures][Missions]",
            "<2026-10-12T18:30:00.000Z> [Notice] <EndMission> Ending mission for player. MissionId[a0000000-0000-4000-8000-000000000002] Player[TestPilot] PlayerId[123456789012] CompletionType[Complete] Reason[Mission Ended] [Team_MissionFeatures][Missions]",
            // Our own mission: no share line.
            "<2026-10-12T19:00:37.669Z> [Notice] <SHUDEvent_OnNotification> Added notification \"Contract Accepted:  Jorrit Dossier: Project Hyperion <EM4>[BP]*</EM4>: \" [166] to queue. New queue size: 1, MissionId: [a0000000-0000-4000-8000-000000000003], ObjectiveId: [] [Team_CoreGameplayFeatures][Missions][Comms]",
            "<2026-10-12T19:00:37.666Z> [Notice] <CLocalMissionPhaseMarker::CreateMarker> Creating objective marker: missionId [a0000000-0000-4000-8000-000000000003], generator name [HockrowAgency_FacilityDelve], contract [Hockrow_FacilityDelve_P3MM_Repeat_0], contractDefinitionId[bbb52b26-4a27-4afa-aac5-9299fde95dbf], objectiveId [8633c538-57aa-e845-9b89-e8cdd1bbe292], markerEntityId [1], zoneHostId [1], position [x: 0, y: 0, z: 0] [Team_MissionFeatures][Missions]",
            "<2026-10-12T21:46:30.460Z> [Notice] <EndMission> Ending mission for player. MissionId[a0000000-0000-4000-8000-000000000003] Player[TestPilot] PlayerId[123456789012] CompletionType[Complete] Reason[Mission Ended] [Team_MissionFeatures][Missions]",
        ]);
        let ended: Vec<&MissionState> = out.iter().filter_map(|o| if let TrackerOutput::MissionEnded { mission } = o { Some(mission) } else { None }).collect();
        assert_eq!(ended.len(), 2, "{out:?}");
        assert_eq!(ended[0].shared_by.as_deref(), Some("210987654321"));
        assert!(ended[0].accepted_at.is_some(), "a shared mission still shows Contract Accepted");
        assert_eq!(ended[1].shared_by, None);
        assert_eq!(ended[1].debug_name.as_deref(), Some("Hockrow_FacilityDelve_P3MM_Repeat_0"));
    }

    #[test]
    fn session_start_resets_missions() {
        let p = LineParser::new();
        let mut t = MissionTracker::new();
        t.apply(p.parse("<2026-10-12T18:44:32.784Z> [Notice] <CLocalMissionPhaseMarker::CreateMarker> Creating objective marker: missionId [a0000000-0000-4000-8000-000000000001], generator name [TheCollector], contract [TheCollector_Intro], contractDefinitionId[028d7a46-bd97-4e32-a5bf-0b1775f05e1c], objectiveId [o], markerEntityId [1], zoneHostId [1], position [x: 0, y: 0, z: 0] [Team_MissionFeatures][Missions]").unwrap());
        assert_eq!(t.active_wikelo().len(), 1);
        t.apply(p.parse("<2026-10-13T21:34:02.356Z> BackupNameAttachment=\" Build(12913470) 13 Oct 26 (18 33 55)\"  -- used by backup system").unwrap());
        assert!(t.active_wikelo().is_empty());
        assert_eq!(t.changelist.as_deref(), Some("12913470"));
    }
}
