//! Binary-independent virtual simulation replay fixtures.
use sculith_util::{
    virtual_objects::{ObjectStatus, Outcome, Position},
    virtual_replay::{Action, Fault, Observation, Sample, replay},
};

const A: Position = Position { x: 0, y: 3, z: 0 };
const B: Position = Position { x: 1, y: 7, z: 0 };

#[test]
fn identical_inputs_reproduce_state_revisions_and_arrivals() {
    let actions = [
        Action::Register {
            id: 42,
            position: A,
        },
        Action::Route {
            id: 42,
            revision: 1,
            goal: [1, 0],
        },
        Action::Step {
            id: 42,
            revision: 2,
            sample: Some(Sample {
                x: 1,
                z: 0,
                surface: None,
            }),
        },
        Action::Step {
            id: 42,
            revision: 2,
            sample: Some(Sample {
                x: 1,
                z: 0,
                surface: Some(7),
            }),
        },
        Action::Step {
            id: 42,
            revision: 3,
            sample: None,
        },
    ];
    let first = replay(8, &actions);
    let second = replay(8, &actions);
    assert_eq!(first, second);
    assert!(matches!(first, Ok(ref report)
        if report.objects == vec![(42, ObjectStatus { position: B, revision: 3, attached: false })]
        && matches!(report.observations[2], Observation::Step(u)
            if u.outcome == Outcome::TerrainUnknown && u.revision == 2)
        && matches!(report.observations[3], Observation::Step(u) if u.outcome == Outcome::Arrived)
        && matches!(report.observations[4], Observation::Step(u) if u.outcome == Outcome::Idle)));
}

#[test]
fn fails_at_the_first_unrecorded_or_wrong_terrain_query() {
    let prefix = [
        Action::Register {
            id: 42,
            position: A,
        },
        Action::Route {
            id: 42,
            revision: 1,
            goal: [1, 0],
        },
    ];
    for sample in [
        None,
        Some(Sample {
            x: 2,
            z: 0,
            surface: Some(7),
        }),
    ] {
        let actions = [
            prefix[0],
            prefix[1],
            Action::Step {
                id: 42,
                revision: 2,
                sample,
            },
        ];
        assert!(matches!(replay(8, &actions), Err(e)
            if e.index == 2 && e.fault == Fault::TerrainTrace { expected: sample, actual: Some([1, 0]) }));
    }
}

#[test]
fn distinguishes_no_query_from_a_cache_miss() {
    let sample = Some(Sample {
        x: 1,
        z: 0,
        surface: None,
    });
    let actions = [
        Action::Register {
            id: 42,
            position: A,
        },
        Action::Step {
            id: 42,
            revision: 1,
            sample,
        },
    ];
    assert!(matches!(replay(8, &actions), Err(e)
        if e.index == 1 && e.fault == Fault::TerrainTrace { expected: sample, actual: None }));
}

#[test]
fn incident_trace_can_be_saved_and_replayed_without_losing_full_width_ids() {
    let trace = [
        Action::Register {
            id: u128::MAX,
            position: A,
        },
        Action::Route {
            id: u128::MAX,
            revision: 1,
            goal: [1, 0],
        },
        Action::Step {
            id: u128::MAX,
            revision: 2,
            sample: Some(Sample {
                x: 1,
                z: 0,
                surface: None,
            }),
        },
    ];
    let decoded =
        serde_json::to_vec(&trace).and_then(|json| serde_json::from_slice::<[Action; 3]>(&json));
    assert!(
        matches!(decoded, Ok(actions) if actions == trace && replay(8, &actions) == replay(8, &trace))
    );
}
