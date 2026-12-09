//! Generated interleavings of writes, replies, reads and clock ticks, checked
//! against a model of the optimistic-display contract (AGENTS.md, "Optimistic
//! display"): a change is settled only by a read of every row it names that
//! started at or after the host accepted it and shows it, and is otherwise
//! dropped by a failure or its bounded deadline.
use std::collections::BTreeMap;
use std::time::Duration;

use proptest::prelude::*;
use proptest::sample::Index;
use tokio::time::Instant;
use wt_core::Domain;
use wt_runtime::{Deadlines, Mutation, Pending, PendingLimits, PendingPhase, Stamp, Target};

const ROWS: u8 = 3;
/// The clock of the process whose stamps the board compares against.
const LOCAL: u64 = 1;
/// Another process: its stamps never order against LOCAL's.
const FOREIGN: u64 = 2;
/// The process that replaced LOCAL after a service restart.
const SUCCESSOR: u64 = 3;

const DOMAIN_SETS: &[&[Domain]] = &[
    &[Domain::Git],
    &[Domain::Github],
    &[Domain::Git, Domain::Metadata],
    &[Domain::Issues],
    &[Domain::Github, Domain::Git],
];

type Rows = BTreeMap<u8, bool>;

#[derive(Clone, Debug)]
struct Set {
    id: u64,
    rows: Vec<u8>,
    value: bool,
    domains: &'static [Domain],
    deadlines: Option<Deadlines>,
}

impl Mutation<Rows> for Set {
    fn key(&self) -> String {
        format!("{:?}", self.rows)
    }
    fn target(&self) -> Target {
        if self.rows.len() == 1 {
            Target::row(None, self.rows[0].to_string())
        } else {
            Target::board(None)
        }
    }
    fn label(&self) -> String {
        format!("setting {:?}", self.rows)
    }
    fn domains(&self) -> &'static [Domain] {
        self.domains
    }
    fn apply(&self, view: &mut Rows) {
        for row in &self.rows {
            view.insert(*row, self.value);
        }
    }
    fn observed(&self, confirmed: &Rows) -> bool {
        self.rows
            .iter()
            .all(|row| confirmed.get(row) == Some(&self.value))
    }
    fn confirming(&self) -> Vec<Target> {
        self.rows
            .iter()
            .map(|row| Target::row(None, row.to_string()))
            .collect()
    }
    fn deadlines(&self) -> Option<Deadlines> {
        self.deadlines
    }
}

#[derive(Clone, Debug)]
enum Op {
    Begin {
        rows: Vec<u8>,
        value: bool,
        domains: usize,
        own_deadlines: bool,
    },
    /// The host performed the write; its stamp is on clock `epoch`, `lag`
    /// seconds before now.
    Accept {
        which: Index,
        epoch: u64,
        lag: i64,
    },
    Uncertain {
        which: Index,
    },
    Fail {
        which: Index,
    },
    /// A read of one row in one domain that started at `start` seconds on
    /// clock `epoch` (0: a restored value, whose start is unknown).
    Read {
        row: u8,
        domain: usize,
        epoch: u64,
        start: Index,
        value: bool,
    },
    Advance {
        seconds: u64,
    },
    Restart,
    Settle,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (
            proptest::collection::btree_set(0..ROWS, 1..=2),
            any::<bool>(),
            0..DOMAIN_SETS.len(),
            proptest::bool::weighted(0.2),
        )
            .prop_map(|(rows, value, domains, own_deadlines)| Op::Begin {
                rows: rows.into_iter().collect(),
                value,
                domains,
                own_deadlines,
            }),
        3 => (any::<Index>(), prop_oneof![4 => Just(LOCAL), 1 => Just(FOREIGN)], 0..3i64)
            .prop_map(|(which, epoch, lag)| Op::Accept { which, epoch, lag }),
        1 => any::<Index>().prop_map(|which| Op::Uncertain { which }),
        1 => any::<Index>().prop_map(|which| Op::Fail { which }),
        6 => (
            0..ROWS,
            0..DOMAIN_SETS.len(),
            prop_oneof![6 => Just(LOCAL), 1 => Just(FOREIGN), 1 => Just(SUCCESSOR), 1 => Just(0)],
            any::<Index>(),
            any::<bool>(),
        )
            .prop_map(|(row, domain, epoch, start, value)| Op::Read {
                row,
                domain,
                epoch,
                start,
                value,
            }),
        3 => prop_oneof![0..3u64, 10..40u64, 50..130u64].prop_map(|seconds| Op::Advance { seconds }),
        1 => Just(Op::Restart),
        2 => Just(Op::Settle),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ModelPhase {
    InFlight {
        deadline: i64,
    },
    Accepted {
        epoch: u64,
        at: i64,
        deadline: i64,
        cap: i64,
        read_after: bool,
    },
    Unconfirmed {
        deadline: i64,
    },
}

impl ModelPhase {
    fn view(&self) -> PendingPhase {
        match self {
            Self::InFlight { .. } => PendingPhase::InFlight,
            Self::Accepted { .. } => PendingPhase::Accepted,
            Self::Unconfirmed { .. } => PendingPhase::Unconfirmed,
        }
    }
}

#[derive(Clone, Debug)]
struct ModelEntry {
    set: Set,
    phase: ModelPhase,
}

/// The contract in milliseconds on one board clock. Stamps are (epoch,
/// offset ms); epoch 0 is unordered.
#[derive(Default)]
struct Model {
    entries: Vec<ModelEntry>,
    confirmed: Rows,
    /// The latest read start per (row, domain).
    observed: BTreeMap<(u8, Domain), (u64, i64)>,
}

fn limits() -> PendingLimits {
    PendingLimits::default()
}

fn ms(duration: Duration) -> i64 {
    duration.as_millis() as i64
}

impl Model {
    fn fresh(&self, set: &Set, epoch: u64, at: i64) -> bool {
        set.domains.iter().all(|domain| {
            set.rows.iter().all(|row| {
                self.observed
                    .get(&(*row, *domain))
                    .is_some_and(|&(read_epoch, start)| {
                        read_epoch != 0 && read_epoch == epoch && start >= at
                    })
            })
        })
    }

    /// Returns the ids that expired while the change was not shown, with the
    /// phase they expired in.
    fn settle(&mut self, now: i64) -> Vec<(u64, PendingPhase)> {
        let mut expired = Vec::new();
        let entries = std::mem::take(&mut self.entries);
        for mut entry in entries {
            let shown = entry
                .set
                .rows
                .iter()
                .all(|row| self.confirmed.get(row) == Some(&entry.set.value));
            if let ModelPhase::Accepted {
                epoch,
                at,
                read_after,
                ..
            } = entry.phase
            {
                let fresh = self.fresh(&entry.set, epoch, at);
                if fresh && shown {
                    continue;
                }
                if let ModelPhase::Accepted { read_after: r, .. } = &mut entry.phase {
                    *r = read_after || fresh;
                }
            }
            let deadline = match entry.phase {
                ModelPhase::Accepted {
                    deadline,
                    cap,
                    read_after: false,
                    ..
                } if now >= deadline => cap,
                ModelPhase::InFlight { deadline }
                | ModelPhase::Accepted { deadline, .. }
                | ModelPhase::Unconfirmed { deadline } => deadline,
            };
            if now >= deadline {
                if !shown {
                    expired.push((entry.set.id, entry.phase.view()));
                }
                continue;
            }
            self.entries.push(entry);
        }
        expired
    }

    fn accepted_bounds(set: &Set) -> (i64, i64) {
        if let Some(bounds) = set.deadlines {
            return (ms(bounds.accepted), ms(bounds.accepted));
        }
        let limits = limits();
        let slow = set.domains.iter().any(|domain| domain.slow_reads());
        let deadline = if slow {
            ms(limits.accepted_remote)
        } else {
            ms(limits.accepted_local)
        };
        let cap = if set.domains.contains(&Domain::Github) {
            ms(limits.accepted_github_cap).max(deadline)
        } else if slow {
            deadline
        } else {
            ms(limits.accepted_local_cap).max(deadline)
        };
        (deadline, cap)
    }
}

/// A stamp on a chosen process clock, from its serialized fields:
/// `Stamp::on_clock_for_test` is behind a feature this crate's own tests could
/// enable only by depending on themselves, which the dependency policy
/// (xtask deps) refuses.
fn stamp(epoch: u64, offset_ms: i64) -> Stamp {
    if epoch == 0 {
        Stamp::unordered()
    } else {
        serde_json::from_value(serde_json::json!({"epoch": epoch, "offset_ms": offset_ms})).unwrap()
    }
}

fn run(ops: Vec<Op>) -> Result<(), TestCaseError> {
    let origin = Instant::now();
    let at = |now: i64| origin + Duration::from_millis(now as u64);
    let mut pending: Pending<Rows, Set> = Pending::new(limits());
    let mut model = Model::default();
    let mut now: i64 = 0;
    let mut begun: Vec<u64> = Vec::new();
    let mut gone: Vec<u64> = Vec::new();
    for row in 0..ROWS {
        model.confirmed.insert(row, false);
    }

    for op in ops {
        let mut expired_real = Vec::new();
        let mut expired_model = Vec::new();
        let mut settle = |pending: &mut Pending<Rows, Set>, model: &mut Model| {
            let observed = model.observed.clone();
            let got = pending.settle(
                &model.confirmed,
                |target: &Target, domain: Domain| {
                    let row: u8 = target.key.as_deref()?.parse().ok()?;
                    observed
                        .get(&(row, domain))
                        .map(|&(epoch, start)| stamp(epoch, start))
                },
                at(now),
            );
            expired_real.extend(got.into_iter().map(|e| (e.mutation.id, e.phase)));
            expired_model.extend(model.settle(now));
        };
        match op {
            Op::Begin {
                rows,
                value,
                domains,
                own_deadlines,
            } => {
                let id = begun.len() as u64 + 1;
                let set = Set {
                    id,
                    rows,
                    value,
                    domains: DOMAIN_SETS[domains],
                    deadlines: own_deadlines.then_some(Deadlines {
                        in_flight: Duration::from_secs(200),
                        accepted: Duration::from_secs(90),
                    }),
                };
                let in_flight = set.deadlines.map_or(limits().in_flight, |d| d.in_flight);
                let key = set.key();
                for entry in &model.entries {
                    if entry.set.key() == key {
                        gone.push(entry.set.id);
                    }
                }
                model.entries.retain(|entry| entry.set.key() != key);
                model.entries.push(ModelEntry {
                    set: set.clone(),
                    phase: ModelPhase::InFlight {
                        deadline: now + ms(in_flight),
                    },
                });
                pending.begin(id, set, at(now));
                begun.push(id);
            }
            Op::Accept { which, epoch, lag } => {
                if begun.is_empty() {
                    continue;
                }
                let id = begun[which.index(begun.len())];
                let stamp_ms = (now - lag * 1000).max(0);
                let live = model.entries.iter_mut().find(|entry| entry.set.id == id);
                let expected = live.is_some();
                if let Some(entry) = live {
                    let (deadline, cap) = Model::accepted_bounds(&entry.set);
                    entry.phase = ModelPhase::Accepted {
                        epoch,
                        at: stamp_ms,
                        deadline: now + deadline,
                        cap: now + cap,
                        read_after: false,
                    };
                }
                let accepted = pending.accept(id, stamp(epoch, stamp_ms), at(now));
                prop_assert_eq!(accepted, expected, "accept of {} after it was gone", id);
            }
            Op::Uncertain { which } => {
                if begun.is_empty() {
                    continue;
                }
                let id = begun[which.index(begun.len())];
                let live = model.entries.iter_mut().find(|entry| entry.set.id == id);
                let expected = live.is_some();
                if let Some(entry) = live {
                    entry.phase = ModelPhase::Unconfirmed {
                        deadline: now + ms(limits().unconfirmed),
                    };
                }
                prop_assert_eq!(pending.uncertain(id, at(now)), expected);
            }
            Op::Fail { which } => {
                if begun.is_empty() {
                    continue;
                }
                let id = begun[which.index(begun.len())];
                let expected = model.entries.iter().any(|entry| entry.set.id == id);
                model.entries.retain(|entry| entry.set.id != id);
                if expected {
                    gone.push(id);
                }
                prop_assert_eq!(pending.remove(id).is_some(), expected);
            }
            Op::Read {
                row,
                domain,
                epoch,
                start,
                value,
            } => {
                // A read starts no later than now; on another clock any
                // offset is as meaningless as any other.
                let start_ms = start.index(now as usize + 1) as i64;
                for domain in DOMAIN_SETS[domain] {
                    model.observed.insert((row, *domain), (epoch, start_ms));
                }
                model.confirmed.insert(row, value);
                settle(&mut pending, &mut model);
            }
            Op::Advance { seconds } => {
                now += seconds as i64 * 1000;
            }
            Op::Restart => {
                for entry in &mut model.entries {
                    if let ModelPhase::Accepted { epoch, at, .. } = &mut entry.phase
                        && *epoch == LOCAL
                    {
                        *epoch = SUCCESSOR;
                        *at = i64::MIN;
                    }
                }
                pending.rebase_accepted(LOCAL, SUCCESSOR);
            }
            Op::Settle => settle(&mut pending, &mut model),
        }

        expired_real.sort_by_key(|(id, _)| *id);
        expired_model.sort_by_key(|(id, _)| *id);
        prop_assert_eq!(&expired_real, &expired_model, "expired at {}ms", now);
        for (id, _) in &expired_model {
            gone.push(*id);
        }
        for entry in &model.entries {
            prop_assert!(
                pending.contains(entry.set.id),
                "{} dropped early at {}ms",
                entry.set.id,
                now
            );
        }
        prop_assert_eq!(
            pending.len(),
            model.entries.len(),
            "an entry outlived the contract at {}ms",
            now
        );
        for id in &gone {
            prop_assert!(!pending.contains(*id), "{} came back", id);
        }
        let phases: Vec<PendingPhase> =
            pending.views().into_iter().map(|view| view.phase).collect();
        let expected: Vec<PendingPhase> = model
            .entries
            .iter()
            .map(|entry| entry.phase.view())
            .collect();
        prop_assert_eq!(phases, expected);
        let mut projected = model.confirmed.clone();
        for entry in &model.entries {
            entry.set.apply(&mut projected);
        }
        prop_assert_eq!(pending.project(&model.confirmed), projected);
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 512,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn pending_changes_settle_expire_and_drop_exactly_as_the_contract_says(
        ops in proptest::collection::vec(op(), 1..60)
    ) {
        run(ops)?;
    }
}
