//! Deterministic reproduction of a bounded virtual-object incident.
//!
//! Capture the observed terrain samples, including misses. Replay never
//! accesses a world, opens chunks, writes a journal, or emits gameplay events.
//! Reported arrivals are observations with the same stable IDs as the journal,
//! not deliveries or acknowledgments.
use super::{
    virtual_journal::{Arrival, ArrivalId},
    virtual_motion::{GroundDelay, GroundProfile, InvalidProfile, MAX_CELLS_PER_STEP},
    virtual_objects::{
        Error, GroundUpdate, ObjectStatus, Outcome, Position, Update, VirtualObjects,
    },
};
use serde::{Deserialize, Serialize};

const MAX_ACTIONS: usize = 65_536;

/// An observed terrain read. `surface: None` means the query missed, not
/// that a query was skipped.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Sample {
    pub x: i32,
    pub z: i32,
    pub surface: Option<i32>,
}

/// Recorded parameters are validated against the same limits as live motion.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RecordedGroundProfile {
    pub speed: u16,
    pub acceleration: u16,
    pub ascent: u8,
    pub descent: u8,
}

impl TryFrom<RecordedGroundProfile> for GroundProfile {
    type Error = InvalidProfile;

    fn try_from(profile: RecordedGroundProfile) -> Result<Self, Self::Error> {
        Self::new(
            profile.speed,
            profile.acceleration,
            profile.ascent,
            profile.descent,
        )
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordedGroundDelay {
    Accelerating,
    TerrainUnknown,
    GradeBlocked,
}

impl From<GroundDelay> for RecordedGroundDelay {
    fn from(delay: GroundDelay) -> Self {
        match delay {
            GroundDelay::Accelerating => Self::Accelerating,
            GroundDelay::TerrainUnknown => Self::TerrainUnknown,
            GroundDelay::GradeBlocked => Self::GradeBlocked,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(remote = "Outcome", rename_all = "snake_case")]
enum OutcomeWire {
    Idle,
    TerrainUnknown,
    Moving,
    Arrived,
}

#[derive(Deserialize, Serialize)]
#[serde(remote = "Update")]
struct UpdateWire {
    position: Position,
    revision: u64,
    #[serde(with = "OutcomeWire")]
    outcome: Outcome,
}

/// Compare an action against the observed result, not just its query coordinates.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GroundExpectation {
    #[serde(with = "UpdateWire")]
    pub update: Update,
    pub delay: Option<RecordedGroundDelay>,
    pub advanced_cells: u8,
}

impl From<GroundUpdate> for GroundExpectation {
    fn from(result: GroundUpdate) -> Self {
        Self {
            update: result.update,
            delay: result.delay.map(Into::into),
            advanced_cells: result.advanced_cells,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Register {
        id: u128,
        position: Position,
    },
    Route {
        id: u128,
        revision: u64,
        goal: [i32; 2],
    },
    RouteSpatial {
        id: u128,
        revision: u64,
        goal: Position,
    },
    Step {
        id: u128,
        revision: u64,
        sample: Option<Sample>,
    },
    GroundStep {
        id: u128,
        revision: u64,
        profile: RecordedGroundProfile,
        /// Ordered reads followed by absent slots. A recorded miss is a
        /// present sample with no surface, not an absent slot.
        samples: [Option<Sample>; MAX_CELLS_PER_STEP as usize],
        /// Omit when only the inputs are known; otherwise detect output drift.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<GroundExpectation>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Observation {
    Revision(u64),
    Step(Update),
    Ground(GroundUpdate),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault {
    Capacity,
    Object(Error),
    TerrainTrace {
        expected: Option<Sample>,
        actual: Option<[i32; 2]>,
    },
    GroundProfile(InvalidProfile),
    GroundTerrainTrace {
        /// Zero-based terrain read within the action.
        query: usize,
        expected: Option<Sample>,
        actual: Option<[i32; 2]>,
    },
    GroundOutput {
        expected: GroundExpectation,
        actual: GroundExpectation,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReplayError {
    /// Zero-based action index; an overlong input is rejected before index zero.
    pub index: usize,
    pub fault: Fault,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Replay {
    pub observations: Vec<Observation>,
    /// Final state sorted by logical ID.
    pub objects: Vec<(u128, ObjectStatus)>,
    /// Order and IDs are deterministic; nothing was dispatched.
    pub arrivals: Vec<Arrival>,
}

/// Reproduce a trace from an empty registry using namespace zero. Stop at the
/// first mismatch rather than hiding it by sampling today's terrain.
pub fn replay(limit: usize, actions: &[Action]) -> Result<Replay, ReplayError> {
    replay_scene(0, limit, actions)
}

/// Supply the same stable namespace as the corresponding durable scene to
/// compare replayed arrivals with its journal. All state starts empty.
pub fn replay_scene(
    namespace: u128,
    limit: usize,
    actions: &[Action],
) -> Result<Replay, ReplayError> {
    if actions.len() > MAX_ACTIONS {
        return Err(ReplayError {
            index: 0,
            fault: Fault::Capacity,
        });
    }
    let mut state = VirtualObjects::new(limit);
    let mut observations = Vec::with_capacity(actions.len());
    let mut arrivals = Vec::new();
    for (index, action) in actions.iter().enumerate() {
        let fail = |fault| ReplayError { index, fault };
        let result = match *action {
            Action::Register { id, position } => {
                state.register(id, position).map(Observation::Revision)
            }
            Action::Route { id, revision, goal } => {
                state.route(id, revision, goal).map(Observation::Revision)
            }
            Action::RouteSpatial { id, revision, goal } => state
                .route_spatial(id, revision, goal)
                .map(Observation::Revision),
            Action::Step {
                id,
                revision,
                sample,
            } => {
                let mut actual = None;
                let result = state.step(id, revision, |x, z| {
                    actual = Some([x, z]);
                    sample
                        .filter(|s| [s.x, s.z] == [x, z])
                        .and_then(|s| s.surface)
                });
                if result.is_ok() && sample.map(|s| [s.x, s.z]) != actual {
                    return Err(ReplayError {
                        index,
                        fault: Fault::TerrainTrace {
                            expected: sample,
                            actual,
                        },
                    });
                }
                result.map(Observation::Step)
            }
            Action::GroundStep {
                id,
                revision,
                profile,
                samples,
                expected,
            } => Ok(Observation::Ground(
                step_grounded(&mut state, id, revision, profile, samples, expected)
                    .map_err(fail)?,
            )),
        };
        let observed = result.map_err(|e| fail(Fault::Object(e)))?;
        if let Some((object, update)) = match (*action, observed) {
            (Action::Step { id, .. }, Observation::Step(update))
            | (Action::GroundStep { id, .. }, Observation::Ground(GroundUpdate { update, .. }))
                if update.outcome == Outcome::Arrived =>
            {
                Some((id, update))
            }
            _ => None,
        } {
            arrivals.push(Arrival {
                id: ArrivalId {
                    namespace,
                    object,
                    revision: update.revision,
                },
                position: update.position,
            });
        }
        observations.push(observed);
    }
    Ok(Replay {
        observations,
        objects: state.iter().collect(),
        arrivals,
    })
}

fn step_grounded(
    state: &mut VirtualObjects,
    id: u128,
    revision: u64,
    profile: RecordedGroundProfile,
    samples: [Option<Sample>; MAX_CELLS_PER_STEP as usize],
    expected: Option<GroundExpectation>,
) -> Result<GroundUpdate, Fault> {
    let profile = GroundProfile::try_from(profile).map_err(Fault::GroundProfile)?;
    let mut next_query = 0;
    let mut mismatch = None;
    let result = state.step_grounded(id, revision, profile, |x, z| {
        let query = next_query;
        next_query += 1;
        let expected = samples.get(query).copied().flatten();
        expected.filter(|s| s.x == x && s.z == z).map_or_else(
            || {
                mismatch.get_or_insert(Fault::GroundTerrainTrace {
                    query,
                    expected,
                    actual: Some([x, z]),
                });
                None
            },
            |sample| sample.surface,
        )
    });
    if let Some(fault) = mismatch {
        return Err(fault);
    }
    let result = result.map_err(Fault::Object)?;
    if let Some((query, &expected)) = samples
        .iter()
        .enumerate()
        .skip(next_query)
        .find(|(_, sample)| sample.is_some())
    {
        return Err(Fault::GroundTerrainTrace {
            query,
            expected,
            actual: None,
        });
    }
    let actual = GroundExpectation::from(result);
    if let Some(expected) = expected.filter(|expected| *expected != actual) {
        return Err(Fault::GroundOutput { expected, actual });
    }
    Ok(result)
}
