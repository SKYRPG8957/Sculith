//! Deterministic reproduction of a bounded virtual-object incident.
//!
//! Capture the observed terrain samples, including misses. Replay never
//! accesses a world, opens chunks, writes a journal, or emits gameplay events.
use super::virtual_objects::{Error, ObjectStatus, Position, Update, VirtualObjects};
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
    Step {
        id: u128,
        revision: u64,
        sample: Option<Sample>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Observation {
    Revision(u64),
    Step(Update),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault {
    Capacity,
    Object(Error),
    TerrainTrace {
        expected: Option<Sample>,
        actual: Option<[i32; 2]>,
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
}

/// Reproduce a trace from an empty registry. Stop at the first mismatch
/// instead of sampling today's terrain and hiding the original failure.
pub fn replay(limit: usize, actions: &[Action]) -> Result<Replay, ReplayError> {
    if actions.len() > MAX_ACTIONS {
        return Err(ReplayError {
            index: 0,
            fault: Fault::Capacity,
        });
    }
    let mut state = VirtualObjects::new(limit);
    let mut observations = Vec::with_capacity(actions.len());
    for (index, action) in actions.iter().enumerate() {
        let result = match *action {
            Action::Register { id, position } => {
                state.register(id, position).map(Observation::Revision)
            }
            Action::Route { id, revision, goal } => {
                state.route(id, revision, goal).map(Observation::Revision)
            }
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
        };
        observations.push(result.map_err(|e| ReplayError {
            index,
            fault: Fault::Object(e),
        })?);
    }
    Ok(Replay {
        observations,
        objects: state.iter().collect(),
    })
}
