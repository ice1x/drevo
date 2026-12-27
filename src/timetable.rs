//! Public-transport routing over a timetable stored in the graph: the
//! earliest arrival for a departure time, or the latest departure for an
//! arrival time.
//!
//! Stops are nodes. A *hop* relationship runs from one stop to the next stop
//! of a trip pattern and carries one entry per trip in parallel list
//! properties: the departure from its start stop, the arrival at its end
//! stop, the trip id and the service id. Times are seconds after midnight of
//! the trip's service day and may pass 86400. Footpaths between stops are
//! relationships with a walking time.
//!
//! [`earliest_arrivals`](crate::timetable::earliest_arrivals()) answers "leave
//! at 08:10 from here, arrive there as early as possible": it returns, for
//! each number of transfers, the earliest journey, when that journey arrives
//! earlier than every journey with fewer transfers. Staying on the same trip
//! from hop to hop is one ride; changing vehicles takes at least the minimum
//! transfer time, whether at one stop or over footpaths (a footpath between
//! two rides takes its walking time, or the transfer time when that is
//! longer); footpaths in a row are bounded by `max_walk`. A trip runs on a
//! day when its service is among that day's services, and its times are
//! shifted by the day's offset, so yesterday's trips past midnight are found
//! with `offset: -86400`.
//!
//! [`latest_departures`](crate::timetable::latest_departures()) answers the
//! other question, "be there by 09:00, leave as late as possible", under the
//! same rules.
//!
//! The search runs in rounds, one more ride per round (RAPTOR): from every
//! stop reached earlier in the previous round it boards every trip leaving
//! later, rides each trip to its end, and then walks on from every stop a
//! ride reached earlier, over footpaths in a row within the walking bound.
//! The latest departure is the same search on the timetable seen in a mirror
//! of time: every hop runs from its end stop to its start stop with its
//! times negated, so "as early as possible" there is "as late as possible"
//! here.
//!
//! ```
//! use drevo::model::{Direction, Edge, Properties};
//! use drevo::timetable::{earliest_arrivals, Endpoint, ServiceDay, TimetableOptions};
//! use serde_json::json;
//!
//! // Trip 7 runs from stop 1 at 08:00 to stop 2 at 08:20.
//! let mut properties = Properties::new();
//! properties.insert("dep", json!([28_800]));
//! properties.insert("arr", json!([30_000]));
//! properties.insert("trip", json!([7]));
//! properties.insert("svc", json!([1]));
//! let hop = Edge {
//!     id: 10,
//!     uuid: [0; 16],
//!     from_id: 1,
//!     to_id: 2,
//!     kind: "HOP".into(),
//!     weight: 1.0,
//!     created_at: 0,
//!     properties,
//! };
//! let options = TimetableOptions {
//!     depart_at: 28_500,
//!     days: vec![ServiceDay { offset: 0, services: vec![1] }],
//!     ..TimetableOptions::default()
//! };
//! let journeys = earliest_arrivals(
//!     &[Endpoint { node: 1, cost: 120 }],
//!     &[Endpoint { node: 2, cost: 60 }],
//!     &options,
//!     &|stop, _direction, visit: &mut dyn FnMut(&Edge)| {
//!         if stop == hop.from_id {
//!             visit(&hop);
//!         }
//!         Ok(())
//!     },
//! )?;
//! assert_eq!(journeys.len(), 1);
//! assert_eq!(journeys[0].depart_at, 28_680); // walk 120 s to catch the 08:00 trip
//! assert_eq!(journeys[0].arrive_at, 30_060);
//! assert_eq!(journeys[0].transfers, 0);
//! # Ok::<(), drevo::error::DrevoError>(())
//! ```

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::rc::Rc;

use serde_json::Value;

use crate::error::{DrevoError, Result};
use crate::model::{Direction, Edge, ValueRef};

/// Where a journey may begin or end: a stop and the seconds it takes to get
/// there from the origin (or from there to the destination).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint {
    /// The stop node.
    pub node: u64,
    /// Seconds between the origin and the stop (or the stop and the destination).
    pub cost: i64,
}

/// A service day: the services that run on it, and where its midnight lies
/// relative to the midnight of the query date.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceDay {
    /// Seconds added to the times of its trips (`0` today, `-86400` yesterday).
    pub offset: i64,
    /// The service ids that run on this day.
    pub services: Vec<i64>,
}

/// The relationship type and property names of the timetable hops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HopFields {
    /// Relationship type of a hop between two consecutive stops.
    pub kind: String,
    /// List property: departure from the start stop, per trip.
    pub dep: String,
    /// List property: arrival at the end stop, per trip.
    pub arr: String,
    /// List property: trip id, per trip.
    pub trip: String,
    /// List property: service id, per trip.
    pub service: String,
}

impl Default for HopFields {
    fn default() -> Self {
        Self {
            kind: "HOP".into(),
            dep: "dep".into(),
            arr: "arr".into(),
            trip: "trip".into(),
            service: "svc".into(),
        }
    }
}

/// The footpaths between stops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkFields {
    /// Relationship types of a footpath.
    pub kinds: Vec<String>,
    /// Numeric property: the walk in seconds.
    pub cost: String,
}

/// What [`earliest_arrivals`] searches over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimetableOptions {
    /// When the journey starts, in seconds after midnight of the query date.
    pub depart_at: i64,
    /// The service days whose trips may be used.
    pub days: Vec<ServiceDay>,
    /// Where the timetable is stored.
    pub hops: HopFields,
    /// Footpaths between rides; `None` allows no walking between stops.
    pub walk: Option<WalkFields>,
    /// Seconds added when changing vehicles at the same stop.
    pub min_transfer: i64,
    /// The most vehicle changes in a journey.
    pub max_transfers: usize,
    /// Journeys arriving later than `depart_at + max_duration` are not returned.
    pub max_duration: Option<i64>,
    /// The most seconds of footpaths in a row - between two rides, or after
    /// the start - `None` for no bound.
    pub max_walk: Option<i64>,
}

impl Default for TimetableOptions {
    fn default() -> Self {
        Self {
            depart_at: 0,
            days: Vec::new(),
            hops: HopFields::default(),
            walk: None,
            min_transfer: 0,
            max_transfers: 4,
            max_duration: None,
            max_walk: None,
        }
    }
}

/// How a leg of a journey is travelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegMode {
    /// From the origin to the first stop.
    Access,
    /// On one vehicle trip.
    Ride,
    /// On a footpath between two stops.
    Walk,
    /// From the last stop to the destination.
    Egress,
}

/// One leg of a journey.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leg {
    /// How the leg is travelled.
    pub mode: LegMode,
    /// The stop the leg leaves from; `None` for the access leg.
    pub from: Option<u64>,
    /// The stop the leg arrives at; `None` for the egress leg.
    pub to: Option<u64>,
    /// When the leg leaves, in seconds after midnight of the query date.
    pub depart: i64,
    /// When the leg arrives.
    pub arrive: i64,
    /// The trip ridden, for a ride.
    pub trip: Option<i64>,
    /// The relationships travelled: the hops of a ride, the footpath of a walk.
    pub hops: Vec<u64>,
}

/// A journey from the origin to the destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Journey {
    /// When to leave the origin: the first ride's departure minus the time
    /// to reach its stop. Without rides, the time asked for
    /// ([`earliest_arrivals`]) or as late as still arrives in time
    /// ([`latest_departures`]).
    pub depart_at: i64,
    /// When the destination is reached: the last ride's arrival plus the
    /// time from its stop.
    pub arrive_at: i64,
    /// Vehicle changes: rides minus one, and zero for a journey without rides.
    pub transfers: usize,
    /// The legs in order.
    pub legs: Vec<Leg>,
}

/// The journeys from any of `starts` to any of `ends` that arrive earliest
/// for their number of transfers, ordered by arrival.
///
/// Each journey arrives strictly earlier than every journey with fewer
/// transfers, so at most `max_transfers + 1` come back. A journey without
/// rides - when a start is also an end, or a footpath joins them - counts as
/// no transfers. `edges_of(stop, Direction::Outgoing, visit)` must visit the
/// relationships leaving `stop`.
///
/// # Errors
///
/// [`DrevoError::InvalidArgument`] for a negative cost, transfer time or
/// walking bound, and for a hop whose lists are missing, not integers or of
/// different lengths, or a footpath with a negative walking time.
pub fn earliest_arrivals<E>(
    starts: &[Endpoint],
    ends: &[Endpoint],
    options: &TimetableOptions,
    edges_of: &E,
) -> Result<Vec<Journey>>
where
    E: Fn(u64, Direction, &mut dyn FnMut(&Edge)) -> Result<()>,
{
    validate(starts, ends, options)?;
    Search::new(ends, options, edges_of, false).run(starts)
}

/// The journeys from any of `starts` to any of `ends` that leave latest for
/// their number of transfers and are at the destination by `arrive_by`,
/// ordered by departure, the latest first.
///
/// Each journey leaves strictly later than every journey with fewer
/// transfers, so at most `max_transfers + 1` come back. `arrive_by` is in
/// seconds after midnight of the query date; `options.depart_at` is not
/// used, and `max_duration` bounds `arrive_by` minus the departure. A journey
/// reports when it really arrives, which may be before `arrive_by`. The rules
/// are those of [`earliest_arrivals`]: transfer time, footpaths, the walking
/// bound and the service days mean the same.
/// `edges_of(stop, Direction::Incoming, visit)` must visit the relationships
/// entering `stop`.
///
/// ```
/// use drevo::model::{Direction, Edge, Properties};
/// use drevo::timetable::{latest_departures, Endpoint, ServiceDay, TimetableOptions};
/// use serde_json::json;
///
/// // Trips 7 and 8 run from stop 1 to stop 2: 08:00 → 08:20 and 08:30 → 08:50.
/// let mut properties = Properties::new();
/// properties.insert("dep", json!([28_800, 30_600]));
/// properties.insert("arr", json!([30_000, 31_800]));
/// properties.insert("trip", json!([7, 8]));
/// properties.insert("svc", json!([1, 1]));
/// let hop = Edge {
///     id: 10,
///     uuid: [0; 16],
///     from_id: 1,
///     to_id: 2,
///     kind: "HOP".into(),
///     weight: 1.0,
///     created_at: 0,
///     properties,
/// };
/// let options = TimetableOptions {
///     days: vec![ServiceDay { offset: 0, services: vec![1] }],
///     ..TimetableOptions::default()
/// };
/// // Be at the destination, 60 s from stop 2, by 08:45.
/// let journeys = latest_departures(
///     &[Endpoint { node: 1, cost: 120 }],
///     &[Endpoint { node: 2, cost: 60 }],
///     31_500,
///     &options,
///     &|stop, _direction, visit: &mut dyn FnMut(&Edge)| {
///         if stop == hop.to_id {
///             visit(&hop);
///         }
///         Ok(())
///     },
/// )?;
/// assert_eq!(journeys.len(), 1);
/// assert_eq!(journeys[0].legs[1].trip, Some(7)); // trip 8 arrives too late
/// assert_eq!(journeys[0].depart_at, 28_680); // 120 s before the 08:00 trip
/// assert_eq!(journeys[0].arrive_at, 30_060);
/// # Ok::<(), drevo::error::DrevoError>(())
/// ```
///
/// # Errors
///
/// As [`earliest_arrivals`].
pub fn latest_departures<E>(
    starts: &[Endpoint],
    ends: &[Endpoint],
    arrive_by: i64,
    options: &TimetableOptions,
    edges_of: &E,
) -> Result<Vec<Journey>>
where
    E: Fn(u64, Direction, &mut dyn FnMut(&Edge)) -> Result<()>,
{
    validate(starts, ends, options)?;
    // In the mirror the journey leaves the destination at `-arrive_by` and
    // the origin is where it ends; a service day lies where its negated
    // offset puts it.
    let mirrored = TimetableOptions {
        depart_at: arrive_by.saturating_neg(),
        days: options
            .days
            .iter()
            .map(|d| ServiceDay {
                offset: d.offset.saturating_neg(),
                services: d.services.clone(),
            })
            .collect(),
        ..options.clone()
    };
    let journeys = Search::new(starts, &mirrored, edges_of, true).run(ends)?;
    Ok(journeys.into_iter().map(out_of_the_mirror).collect())
}

/// A journey found on the mirrored timetable, as it is travelled: the legs in
/// the opposite order and direction, with their times negated.
fn out_of_the_mirror(journey: Journey) -> Journey {
    let legs = journey
        .legs
        .into_iter()
        .rev()
        .map(|leg| Leg {
            mode: match leg.mode {
                LegMode::Access => LegMode::Egress,
                LegMode::Egress => LegMode::Access,
                mode => mode,
            },
            from: leg.to,
            to: leg.from,
            depart: leg.arrive.saturating_neg(),
            arrive: leg.depart.saturating_neg(),
            trip: leg.trip,
            hops: leg.hops.into_iter().rev().collect(),
        })
        .collect();
    Journey {
        depart_at: journey.arrive_at.saturating_neg(),
        arrive_at: journey.depart_at.saturating_neg(),
        transfers: journey.transfers,
        legs,
    }
}

fn validate(starts: &[Endpoint], ends: &[Endpoint], options: &TimetableOptions) -> Result<()> {
    if let Some(e) = starts.iter().chain(ends).find(|e| e.cost < 0) {
        return Err(DrevoError::InvalidArgument(format!(
            "the cost of a start or end stop must not be negative, got {}",
            e.cost
        )));
    }
    if options.min_transfer < 0 {
        return Err(DrevoError::InvalidArgument(format!(
            "minTransfer must not be negative, got {}",
            options.min_transfer
        )));
    }
    if let Some(d) = options.max_duration.filter(|d| *d < 0) {
        return Err(DrevoError::InvalidArgument(format!(
            "maxDuration must not be negative, got {d}"
        )));
    }
    if let Some(w) = options.max_walk.filter(|w| *w < 0) {
        return Err(DrevoError::InvalidArgument(format!(
            "maxWalk must not be negative, got {w}"
        )));
    }
    Ok(())
}

/// One trip of a hop: its times on its service day, its trip and service.
#[derive(Debug, Clone, Copy)]
struct Entry {
    dep: i64,
    arr: i64,
    trip: i64,
    service: i64,
}

/// A hop leaving a stop, its entries sorted by departure.
#[derive(Debug)]
struct Hop {
    edge: u64,
    to: u64,
    entries: Vec<Entry>,
}

/// What leaves a stop: hops, footpaths, and where each trip leaves it.
#[derive(Debug, Default)]
struct StopData {
    hops: Vec<Hop>,
    /// `(to, seconds, relationship)`.
    walks: Vec<(u64, i64, u64)>,
    /// `(hop, entry)` of each time a trip leaves this stop, ordered by the
    /// entry's trip: one flat list rather than a map of lists, as a stop may
    /// see thousands of trips that each leave it once.
    trips: Vec<(u32, u32)>,
}

impl StopData {
    /// `(hop, entry)` of each time `trip` leaves this stop.
    fn calls(&self, trip: i64) -> impl Iterator<Item = (usize, usize)> + '_ {
        let from = self.trips.partition_point(|&c| self.trip_of(c) < trip);
        self.trips[from..]
            .iter()
            .take_while(move |&&c| self.trip_of(c) == trip)
            .map(|&(h, i)| (h as usize, i as usize))
    }

    fn trip_of(&self, (h, i): (u32, u32)) -> i64 {
        self.hops[h as usize].entries[i as usize].trip
    }
}

/// How a stop was reached in a round.
#[derive(Debug, Clone)]
enum Parent {
    /// From the origin.
    Access,
    /// On a trip boarded at `board` in the previous round.
    Ride {
        board: u64,
        depart: i64,
        trip: i64,
        /// Where the trip's hops start in the round's scanned hops, and
        /// how many lead here.
        scan: usize,
        hops: usize,
    },
    /// Over footpaths in a row from a stop a ride reached this round (or
    /// from the start in round 0): each step's `(from, relationship,
    /// departure)`, in order.
    Walk { steps: Vec<(u64, u64, i64)> },
}

#[derive(Debug, Clone)]
struct Label {
    time: i64,
    /// When a vehicle can be boarded here: after a ride, `time` plus the
    /// transfer time; over footpaths, the later of the arrival and the
    /// readiness where the chain began.
    ready: i64,
    parent: Parent,
}

/// The ways a stop was reached in one round.
#[derive(Debug, Default, Clone)]
struct Reach {
    access: Option<Label>,
    ride: Option<Label>,
    walk: Option<Label>,
}

/// Which way of reaching a stop a leg continues from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Via {
    Access,
    Ride,
    Walk,
}

impl Reach {
    fn get(&self, via: Via) -> Option<&Label> {
        match via {
            Via::Access => self.access.as_ref(),
            Via::Ride => self.ride.as_ref(),
            Via::Walk => self.walk.as_ref(),
        }
    }

    /// The earliest arrival, and how; on a tie, not on foot, so a chain of
    /// footpaths always ends.
    fn arrival(&self) -> Option<(i64, Via)> {
        [Via::Access, Via::Ride, Via::Walk]
            .into_iter()
            .filter_map(|v| self.get(v).map(|l| (l.time, v)))
            .min_by_key(|(t, _)| *t)
    }

    /// The earliest time a vehicle can be boarded, and how the stop was
    /// reached for it.
    fn ready(&self) -> Option<(i64, Via)> {
        [Via::Access, Via::Walk, Via::Ride]
            .into_iter()
            .filter_map(|v| self.get(v).map(|l| (l.ready, v)))
            .min_by_key(|(t, _)| *t)
    }
}

struct Search<'a, E> {
    options: &'a TimetableOptions,
    edges_of: &'a E,
    /// Whether the timetable is read in a mirror of time, for
    /// [`latest_departures`]: see [`load_stop`].
    mirror: bool,
    /// The cheapest egress per end stop.
    egress: HashMap<u64, i64>,
    /// The services of each day.
    days: Vec<(i64, HashSet<i64>)>,
    limit: i64,
    stops: HashMap<u64, Rc<StopData>>,
    /// Per round, how each stop was reached.
    rounds: Vec<HashMap<u64, Reach>>,
    /// Per round, the hops scanned along each boarded trip, one trip after
    /// the other.
    scans: Vec<Vec<u64>>,
    best_arrival: HashMap<u64, i64>,
    best_ready: HashMap<u64, i64>,
    /// The least walking in a row any way to each stop ended with; always 0
    /// without a walking bound.
    best_walked: HashMap<u64, i64>,
}

impl<'a, E> Search<'a, E>
where
    E: Fn(u64, Direction, &mut dyn FnMut(&Edge)) -> Result<()>,
{
    fn new(
        ends: &[Endpoint],
        options: &'a TimetableOptions,
        edges_of: &'a E,
        mirror: bool,
    ) -> Self {
        let mut egress = HashMap::new();
        for e in ends {
            let cost = egress.entry(e.node).or_insert(e.cost);
            *cost = (*cost).min(e.cost);
        }
        Self {
            options,
            edges_of,
            mirror,
            egress,
            days: options
                .days
                .iter()
                .map(|d| (d.offset, d.services.iter().copied().collect()))
                .collect(),
            limit: options
                .max_duration
                .map_or(i64::MAX, |d| options.depart_at.saturating_add(d)),
            stops: HashMap::new(),
            rounds: Vec::new(),
            scans: Vec::new(),
            best_arrival: HashMap::new(),
            best_ready: HashMap::new(),
            best_walked: HashMap::new(),
        }
    }

    fn run(mut self, starts: &[Endpoint]) -> Result<Vec<Journey>> {
        let o = self.options;
        let mut round = HashMap::new();
        let mut marked = HashSet::new();
        for s in starts {
            let time = o.depart_at.saturating_add(s.cost);
            if time > self.limit {
                continue;
            }
            let reach: &mut Reach = round.entry(s.node).or_default();
            if reach.access.as_ref().is_none_or(|l| time < l.time) {
                reach.access = Some(Label {
                    time,
                    ready: time,
                    parent: Parent::Access,
                });
                self.improve(s.node, time, time, 0, &mut marked);
            }
        }
        let accessed: Vec<(u64, i64, i64)> = round
            .iter()
            .filter_map(|(stop, r)| r.access.as_ref().map(|l| (*stop, l.time, l.ready)))
            .collect();
        self.walk_from(&accessed, &mut round, &mut marked, i64::MAX)?;
        self.rounds.push(round);
        self.scans.push(Vec::new());

        // The best arrival at the destination so far, and the journeys.
        let mut best = i64::MAX;
        let mut found: Vec<(usize, u64, i64)> = Vec::new();
        if let Some((end, arrive)) = self.destination(0) {
            best = arrive;
            found.push((0, end, arrive));
        }
        for k in 1..=o.max_transfers.saturating_add(1) {
            if marked.is_empty() {
                break;
            }
            let bound = best.min(self.limit.saturating_add(1));
            marked = self.ride_round(k, &marked, bound)?;
            if let Some((end, arrive)) = self.destination(k) {
                if arrive < best {
                    best = arrive;
                    found.push((k, end, arrive));
                }
            }
        }

        let mut journeys: Vec<Journey> = Vec::new();
        for (k, end, arrive) in found {
            let journey = self.journey(k, end, arrive);
            // Zero rides and one ride are both no transfers: keep the earlier.
            journeys.retain(|j| j.transfers != journey.transfers);
            journeys.push(journey);
        }
        journeys.sort_by_key(|j| j.arrive_at);
        Ok(journeys)
    }

    /// Records a better arrival, boarding time or walking balance at `stop`;
    /// marks it when it can now board earlier.
    fn improve(
        &mut self,
        stop: u64,
        arrival: i64,
        ready: i64,
        walked: i64,
        marked: &mut HashSet<u64>,
    ) {
        let a = self.best_arrival.entry(stop).or_insert(i64::MAX);
        *a = (*a).min(arrival);
        let w = self.best_walked.entry(stop).or_insert(i64::MAX);
        *w = (*w).min(walked);
        let r = self.best_ready.entry(stop).or_insert(i64::MAX);
        if ready < *r {
            *r = ready;
            marked.insert(stop);
        }
    }

    /// Whether arriving at `stop` at `time` (ready to board at `ready`, with
    /// `walked` seconds of footpaths behind it) is better in some way than
    /// anything found so far. Less walking counts: with a walking bound such
    /// a way can walk on where an earlier one could not.
    fn better(&self, stop: u64, time: i64, ready: i64, walked: i64) -> bool {
        let best = |table: &HashMap<u64, i64>| table.get(&stop).copied().unwrap_or(i64::MAX);
        time < best(&self.best_arrival)
            || ready < best(&self.best_ready)
            || walked < best(&self.best_walked)
    }

    /// The earliest arrival at the destination over the stops reached in
    /// round `k`.
    fn destination(&self, k: usize) -> Option<(u64, i64)> {
        let round = &self.rounds[k];
        self.egress
            .iter()
            .filter_map(|(stop, cost)| {
                let (time, _) = round.get(stop)?.arrival()?;
                let arrive = time.saturating_add(*cost);
                (arrive <= self.limit).then_some((*stop, arrive))
            })
            .min_by_key(|(stop, arrive)| (*arrive, *stop))
    }

    fn stop(&mut self, stop: u64) -> Result<Rc<StopData>> {
        if let Some(data) = self.stops.get(&stop) {
            return Ok(Rc::clone(data));
        }
        let data = Rc::new(load_stop(stop, self.options, self.edges_of, self.mirror)?);
        self.stops.insert(stop, Rc::clone(&data));
        Ok(data)
    }

    /// Walks on from each `(stop, time, ready)` in the round being built, over
    /// footpaths in a row, earliest first (Dijkstra).
    ///
    /// Without a walking bound a stop is settled once, at its earliest time:
    /// a way there that is no better than what earlier rounds found is not
    /// walked on from either, since those rounds walked on from there. With
    /// `max_walk`, a way that arrives later but has walked less may still
    /// walk on where the earliest cannot, so a stop keeps every way not beaten
    /// on both time and walking, and only a bounded chain is pruned; its
    /// label stays the earliest.
    fn walk_from(
        &mut self,
        from: &[(u64, i64, i64)],
        round: &mut HashMap<u64, Reach>,
        marked: &mut HashSet<u64>,
        bound: i64,
    ) -> Result<()> {
        if self.options.walk.is_none() {
            return Ok(());
        }
        let max_walk = self.options.max_walk;
        // (time, walked, stop, ready, the steps so far).
        type Way = (i64, i64, u64, i64, Vec<(u64, u64, i64)>);
        let mut heap: BinaryHeap<Reverse<Way>> = from
            .iter()
            .map(|&(stop, time, ready)| Reverse((time, 0, stop, ready, Vec::new())))
            .collect();
        let mut frontier: HashMap<u64, Vec<(i64, i64)>> = HashMap::new();
        while let Some(Reverse((time, walked, stop, ready, steps))) = heap.pop() {
            let known = frontier.entry(stop).or_default();
            if known.iter().any(|&(t, w)| t <= time && w <= walked) {
                continue;
            }
            known.push((time, walked));
            let data = self.stop(stop)?;
            for &(to, seconds, edge) in &data.walks {
                let t = time.saturating_add(seconds);
                // Walking only counts against the bound when there is one,
                // so that without it a stop is settled once, as before.
                let w = max_walk.map_or(0, |_| walked.saturating_add(seconds));
                if t > self.limit || t >= bound || max_walk.is_some_and(|m| w > m) {
                    continue;
                }
                let r = ready.max(t);
                if max_walk.is_none() && !self.better(to, t, r, w) {
                    continue;
                }
                let mut path = steps.clone();
                path.push((stop, edge, time));
                if self.better(to, t, r, w) {
                    let reach = round.entry(to).or_default();
                    if reach.walk.as_ref().is_none_or(|l| t < l.time) {
                        reach.walk = Some(Label {
                            time: t,
                            ready: r,
                            parent: Parent::Walk {
                                steps: path.clone(),
                            },
                        });
                    }
                    self.improve(to, t, r, w, marked);
                }
                heap.push(Reverse((t, w, to, r, path)));
            }
        }
        Ok(())
    }

    /// Round `k`: board every trip leaving a stop marked in round `k - 1`,
    /// ride it to its end, then walk. Returns the stops marked in round `k`.
    fn ride_round(&mut self, k: usize, marked: &HashSet<u64>, bound: i64) -> Result<HashSet<u64>> {
        let min_transfer = self.options.min_transfer;
        // Every boarding: (departure, stop, hop, entry, day).
        let mut boardings: Vec<(i64, u64, u32, u32, u32)> = Vec::new();
        let mut sorted: Vec<u64> = marked.iter().copied().collect();
        sorted.sort_unstable();
        for stop in sorted {
            let Some((ready, _)) = self.rounds[k - 1].get(&stop).and_then(Reach::ready) else {
                continue;
            };
            let data = self.stop(stop)?;
            for (h, hop) in data.hops.iter().enumerate() {
                for (d, (offset, services)) in self.days.iter().enumerate() {
                    let first = hop
                        .entries
                        .partition_point(|e| e.dep.saturating_add(*offset) < ready);
                    for (i, e) in hop.entries.iter().enumerate().skip(first) {
                        let dep = e.dep.saturating_add(*offset);
                        if dep >= bound || dep > self.limit {
                            break;
                        }
                        if services.contains(&e.service) {
                            // `load_stop` checked that hop and entry
                            // indexes fit; days are a short list.
                            boardings.push((dep, stop, h as u32, i as u32, d as u32));
                        }
                    }
                }
            }
        }
        boardings.sort_unstable();

        let mut round: HashMap<u64, Reach> = HashMap::new();
        let mut next = HashSet::new();
        let mut scans: Vec<u64> = Vec::new();
        // (hop relationship, entry, day) already ridden this round: the hop
        // and entry name the trip.
        let mut ridden: HashSet<(u64, u32, u32)> = HashSet::new();
        let mut reached: Vec<u64> = Vec::new();
        for (depart, board, h, i, d) in boardings {
            let offset = self.days[d as usize].0;
            let mut data = self.stop(board)?;
            let (mut h, mut i) = (h as usize, i as usize);
            let trip = data.hops[h].entries[i].trip;
            let scan = scans.len();
            loop {
                let hop = &data.hops[h];
                if !ridden.insert((hop.edge, i as u32, d)) {
                    break;
                }
                scans.push(hop.edge);
                let entry = hop.entries[i];
                let arrive = entry.arr.saturating_add(offset);
                if arrive >= bound || arrive > self.limit {
                    break;
                }
                let to = hop.to;
                // A ride arrives with no walking behind it: even where an
                // earlier way exists, it may walk on where that one could not.
                if self.better(to, arrive, arrive.saturating_add(min_transfer), 0) {
                    let reach = round.entry(to).or_default();
                    if reach.ride.as_ref().is_none_or(|l| arrive < l.time) {
                        reach.ride = Some(Label {
                            time: arrive,
                            ready: arrive.saturating_add(min_transfer),
                            parent: Parent::Ride {
                                board,
                                depart,
                                trip,
                                scan,
                                hops: scans.len() - scan,
                            },
                        });
                        reached.push(to);
                    }
                    self.improve(
                        to,
                        arrive,
                        arrive.saturating_add(min_transfer),
                        0,
                        &mut next,
                    );
                }
                // The same trip, leaving the stop it just reached.
                data = self.stop(to)?;
                let Some((nh, ni)) = data
                    .calls(trip)
                    .filter(|&(nh, ni)| {
                        let e = data.hops[nh].entries[ni];
                        e.service == entry.service && e.dep >= entry.arr
                    })
                    .min_by_key(|&(nh, ni)| data.hops[nh].entries[ni].dep)
                else {
                    break;
                };
                h = nh;
                i = ni;
            }
        }
        let walkers: Vec<(u64, i64, i64)> = reached
            .into_iter()
            .collect::<HashSet<_>>()
            .into_iter()
            .filter_map(|stop| {
                round
                    .get(&stop)?
                    .ride
                    .as_ref()
                    .map(|l| (stop, l.time, l.ready))
            })
            .collect();
        self.walk_from(&walkers, &mut round, &mut next, bound)?;
        self.rounds.push(round);
        self.scans.push(scans);
        Ok(next)
    }

    /// The journey of round `k` arriving at `end` at `arrive`.
    fn journey(&self, k: usize, end: u64, arrive: i64) -> Journey {
        let o = self.options;
        let mut legs = Vec::new();
        let mut round = k;
        let mut stop = end;
        let (time, mut via) = self.rounds[k][&end]
            .arrival()
            .unwrap_or((arrive, Via::Access));
        legs.push(Leg {
            mode: LegMode::Egress,
            from: Some(end),
            to: None,
            depart: time,
            arrive,
            trip: None,
            hops: Vec::new(),
        });
        // A journey has at most one leg per stop and round.
        let most = self.rounds.iter().map(HashMap::len).sum::<usize>() + 2;
        while legs.len() <= most {
            let Some(label) = self.rounds[round].get(&stop).and_then(|r| r.get(via)) else {
                break;
            };
            match &label.parent {
                Parent::Access => {
                    legs.push(Leg {
                        mode: LegMode::Access,
                        from: None,
                        to: Some(stop),
                        depart: o.depart_at,
                        arrive: label.time,
                        trip: None,
                        hops: Vec::new(),
                    });
                    break;
                }
                Parent::Walk { steps } => {
                    let mut arrive = label.time;
                    for &(from, edge, depart) in steps.iter().rev() {
                        legs.push(Leg {
                            mode: LegMode::Walk,
                            from: Some(from),
                            to: Some(stop),
                            depart,
                            arrive,
                            trip: None,
                            hops: vec![edge],
                        });
                        stop = from;
                        arrive = depart;
                    }
                    // A chain begins where a ride arrived this round, or at
                    // a start in round 0.
                    via = if round == 0 { Via::Access } else { Via::Ride };
                }
                Parent::Ride {
                    board,
                    depart,
                    trip,
                    scan,
                    hops,
                } => {
                    legs.push(Leg {
                        mode: LegMode::Ride,
                        from: Some(*board),
                        to: Some(stop),
                        depart: *depart,
                        arrive: label.time,
                        trip: Some(*trip),
                        hops: self.scans[round][*scan..*scan + *hops].to_vec(),
                    });
                    stop = *board;
                    round -= 1;
                    let reach = &self.rounds[round][board];
                    via = [Via::Access, Via::Walk, Via::Ride]
                        .into_iter()
                        .filter_map(|v| {
                            let l = reach.get(v)?;
                            (l.ready <= *depart).then_some((l.ready, v))
                        })
                        .min_by_key(|(ready, _)| *ready)
                        .map_or(Via::Access, |(_, v)| v);
                }
            }
        }
        legs.reverse();
        // Leave as late as the first ride allows: the legs before it move later.
        if let Some(first) = legs.iter().position(|l| l.mode == LegMode::Ride) {
            let slack = legs[first].depart - legs[first - 1].arrive;
            for leg in &mut legs[..first] {
                leg.depart += slack;
                leg.arrive += slack;
            }
        }
        let rides = legs.iter().filter(|l| l.mode == LegMode::Ride).count();
        Journey {
            depart_at: legs.first().map_or(o.depart_at, |l| l.depart),
            arrive_at: arrive,
            transfers: rides.saturating_sub(1),
            legs,
        }
    }
}

/// Reads the hops and footpaths leaving `stop`.
///
/// In the mirror they are the ones entering it, each seen from its end: a
/// hop leads to its start stop, and a trip "leaves" at its negated arrival
/// and "arrives" at its negated departure.
fn load_stop<E>(
    stop: u64,
    options: &TimetableOptions,
    edges_of: &E,
    mirror: bool,
) -> Result<StopData>
where
    E: Fn(u64, Direction, &mut dyn FnMut(&Edge)) -> Result<()>,
{
    let fields = &options.hops;
    let mut data = StopData::default();
    let mut error = None;
    let direction = if mirror {
        Direction::Incoming
    } else {
        Direction::Outgoing
    };
    edges_of(stop, direction, &mut |edge: &Edge| {
        let (here, there) = if mirror {
            (edge.to_id, edge.from_id)
        } else {
            (edge.from_id, edge.to_id)
        };
        if error.is_some() || here != stop {
            return;
        }
        if edge.kind == fields.kind {
            match read_hop(edge, fields) {
                Ok(mut hop) => {
                    if mirror {
                        hop.to = there;
                        for e in &mut hop.entries {
                            (e.dep, e.arr) = (e.arr.saturating_neg(), e.dep.saturating_neg());
                        }
                        hop.entries.sort_by_key(|e| (e.dep, e.trip));
                    }
                    data.hops.push(hop);
                }
                Err(e) => error = Some(e),
            }
        } else if let Some(walk) = options
            .walk
            .as_ref()
            .filter(|w| w.kinds.contains(&edge.kind))
        {
            match edge.properties.get(&walk.cost).as_deref() {
                None | Some(Value::Null) => {}
                Some(v) => match whole(v) {
                    Some(s) if s >= 0 => data.walks.push((there, s, edge.id)),
                    _ => {
                        error = Some(DrevoError::InvalidArgument(format!(
                            "relationship {} of type {}: `{}` must be a non-negative number of seconds, got {v}",
                            edge.id, edge.kind, walk.cost
                        )));
                    }
                },
            }
        }
    })?;
    if let Some(e) = error {
        return Err(e);
    }
    data.hops.sort_by_key(|h| h.edge);
    data.walks.sort_unstable();
    data.hops.shrink_to_fit();
    data.walks.shrink_to_fit();
    let calls = data.hops.iter().map(|h| h.entries.len()).sum();
    let mut trips = Vec::with_capacity(calls);
    for (h, hop) in data.hops.iter().enumerate() {
        for (i, e) in hop.entries.iter().enumerate() {
            let (Ok(h), Ok(i)) = (u32::try_from(h), u32::try_from(i)) else {
                return Err(DrevoError::InvalidArgument(format!(
                    "stop {stop}: more than {} hops or trips on one hop",
                    u32::MAX
                )));
            };
            trips.push((e.trip, h, i));
        }
    }
    trips.sort_unstable();
    let trips = trips.into_iter().map(|(_, h, i)| (h, i)).collect();
    data.trips = trips;
    Ok(data)
}

/// A whole number from JSON.
fn whole(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| {
        v.as_f64()
            .filter(|f| f.is_finite() && f.fract() == 0.0)
            .map(|f| f as i64)
    })
}

fn read_hop(edge: &Edge, fields: &HopFields) -> Result<Hop> {
    let list = |name: &str| -> Result<Vec<i64>> {
        let refuse = || {
            DrevoError::InvalidArgument(format!(
                "relationship {} of type {}: `{name}` must be a list of whole numbers",
                edge.id, edge.kind
            ))
        };
        // A list of numbers is stored packed: read without a JSON copy.
        if let Some(numbers) = edge.properties.numbers(name) {
            return (0..numbers.len())
                .map(|i| numbers.whole(i).ok_or_else(refuse))
                .collect();
        }
        match edge.properties.get_ref(name).and_then(ValueRef::as_json) {
            Some(Value::Array(items)) => {
                items.iter().map(|v| whole(v).ok_or_else(refuse)).collect()
            }
            _ => Err(refuse()),
        }
    };
    let (dep, arr, trip, service) = (
        list(&fields.dep)?,
        list(&fields.arr)?,
        list(&fields.trip)?,
        list(&fields.service)?,
    );
    if arr.len() != dep.len() || trip.len() != dep.len() || service.len() != dep.len() {
        return Err(DrevoError::InvalidArgument(format!(
            "relationship {} of type {}: `{}`, `{}`, `{}` and `{}` must have the same length",
            edge.id, edge.kind, fields.dep, fields.arr, fields.trip, fields.service
        )));
    }
    let mut entries: Vec<Entry> = (0..dep.len())
        .map(|i| Entry {
            dep: dep[i],
            arr: arr[i],
            trip: trip[i],
            service: service[i],
        })
        .collect();
    if let Some(e) = entries.iter().find(|e| e.arr < e.dep) {
        return Err(DrevoError::InvalidArgument(format!(
            "relationship {} of type {}: trip {} arrives ({}) before it departs ({})",
            edge.id, edge.kind, e.trip, e.arr, e.dep
        )));
    }
    entries.sort_by_key(|e| (e.dep, e.trip));
    Ok(Hop {
        edge: edge.id,
        to: edge.to_id,
        entries,
    })
}
