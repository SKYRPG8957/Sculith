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

use sculith_util::{
    virtual_journal::{Arrival, ArrivalId, VirtualJournal},
    virtual_motion::{GroundDelay, GroundProfile, InvalidProfile},
    virtual_objects::{GroundUpdate, Update},
    virtual_replay::{GroundExpectation, RecordedGroundProfile, replay_scene},
};

const SCENE: u128 = u128::MAX - 1;
const CART: u128 = u128::MAX;
const CART_PROFILE: RecordedGroundProfile = RecordedGroundProfile {
    speed: 768,
    acceleration: 128,
    ascent: 1,
    descent: 1,
};

const fn sample(x: i32, y: Option<i32>) -> Sample {
    Sample {
        x,
        z: 0,
        surface: y,
    }
}

fn cart_step(
    previous: u64,
    samples: [Option<Sample>; 4],
    position: Position,
    revision: u64,
    outcome: Outcome,
    delay: Option<GroundDelay>,
    advanced_cells: u8,
) -> Action {
    Action::GroundStep {
        id: CART,
        revision: previous,
        profile: CART_PROFILE,
        samples,
        expected: Some(GroundExpectation::from(GroundUpdate {
            update: Update {
                position,
                revision,
                outcome,
            },
            delay,
            advanced_cells,
        })),
    }
}

fn cart_trace() -> [Action; 10] {
    let x1 = Position { x: 1, y: 4, z: 0 };
    let x2 = Position { x: 2, ..x1 };
    let x3 = Position { x: 3, y: 5, z: 0 };
    let x4 = Position { x: 4, ..x3 };
    [
        Action::Register {
            id: CART,
            position: A,
        },
        Action::Route {
            id: CART,
            revision: 1,
            goal: [4, 0],
        },
        cart_step(
            2,
            [None; 4],
            A,
            3,
            Outcome::Idle,
            Some(GroundDelay::Accelerating),
            0,
        ),
        cart_step(
            3,
            [Some(sample(1, Some(4))), None, None, None],
            x1,
            4,
            Outcome::Moving,
            None,
            1,
        ),
        cart_step(
            4,
            [Some(sample(2, Some(4))), Some(sample(3, None)), None, None],
            x2,
            5,
            Outcome::Moving,
            Some(GroundDelay::TerrainUnknown),
            1,
        ),
        cart_step(
            5,
            [None; 4],
            x2,
            6,
            Outcome::Idle,
            Some(GroundDelay::Accelerating),
            0,
        ),
        cart_step(
            6,
            [Some(sample(3, Some(8))), None, None, None],
            x2,
            6,
            Outcome::Idle,
            Some(GroundDelay::GradeBlocked),
            0,
        ),
        cart_step(
            6,
            [Some(sample(3, Some(5))), None, None, None],
            x3,
            7,
            Outcome::Moving,
            None,
            1,
        ),
        cart_step(
            7,
            [Some(sample(4, Some(5))), None, None, None],
            x4,
            8,
            Outcome::Arrived,
            None,
            1,
        ),
        cart_step(8, [None; 4], x4, 8, Outcome::Idle, None, 0),
    ]
}

#[test]
fn recorded_ground_motion_repeats_and_matches_durable_arrival() -> Result<(), String> {
    let trace = cart_trace();
    let encoded = serde_json::to_vec(&trace).map_err(|e| e.to_string())?;
    let decoded: [Action; 10] = serde_json::from_slice(&encoded).map_err(|e| e.to_string())?;
    assert_eq!(trace, decoded);
    let first = replay_scene(SCENE, 8, &trace).map_err(|e| format!("{e:?}"))?;
    let repeat = replay_scene(SCENE, 8, &decoded).map_err(|e| format!("{e:?}"))?;
    assert_eq!(first, repeat);
    assert_eq!(
        first.arrivals,
        [Arrival {
            id: ArrivalId {
                namespace: SCENE,
                object: CART,
                revision: 8
            },
            position: Position { x: 4, y: 5, z: 0 },
        }]
    );

    let directory = std::env::temp_dir().join(format!("sculith-replay-{}", std::process::id()));
    std::fs::create_dir(&directory).map_err(|e| e.to_string())?;
    let journal_path = directory.join("cart.json");
    let outcome = (|| {
        let mut journal =
            VirtualJournal::open(journal_path.clone(), SCENE, 8).map_err(|e| format!("{e:?}"))?;
        let profile = GroundProfile::new(768, 128, 1, 1).map_err(|e| format!("{e:?}"))?;
        for (action, observed) in trace.into_iter().zip(first.observations) {
            match action {
                Action::Register { id, position } => {
                    assert_eq!(
                        observed,
                        Observation::Revision(
                            journal
                                .register(id, position)
                                .map_err(|e| format!("{e:?}"))?
                        )
                    );
                }
                Action::Route { id, revision, goal } => {
                    assert_eq!(
                        observed,
                        Observation::Revision(
                            journal
                                .route(id, revision, goal)
                                .map_err(|e| format!("{e:?}"))?
                        )
                    );
                }
                Action::GroundStep {
                    id,
                    revision,
                    samples,
                    ..
                } => {
                    let mut samples = samples.into_iter().flatten();
                    let actual = journal
                        .step_grounded_batch(&[(id, revision)], profile, |x, z| {
                            samples
                                .next()
                                .filter(|s| (s.x, s.z) == (x, z))
                                .and_then(|s| s.surface)
                        })
                        .map_err(|e| format!("{e:?}"))?;
                    assert_eq!(
                        actual
                            .first()
                            .map(|(_, update)| Observation::Ground(*update)),
                        Some(observed)
                    );
                    assert!(samples.next().is_none());
                    // Exercise a real reload between all recorded steps, including a fractional acceleration step.
                    drop(journal);
                    journal = VirtualJournal::open(journal_path.clone(), SCENE, 8)
                        .map_err(|e| format!("{e:?}"))?;
                }
                Action::Step { .. } | Action::RouteSpatial { .. } => {
                    return Err("cart fixture unexpectedly used non-grounded motion".into());
                }
            }
        }
        assert_eq!(
            journal.pending().map_err(|e| format!("{e:?}"))?,
            first.arrivals
        );
        assert_eq!(
            journal
                .objects()
                .map_err(|e| format!("{e:?}"))?
                .iter()
                .collect::<Vec<_>>(),
            first.objects
        );
        Ok(())
    })();
    std::fs::remove_dir_all(directory).map_err(|e| e.to_string())?;
    outcome
}

#[test]
fn changed_ground_height_reports_first_output_divergence() {
    let mut trace = cart_trace();
    if let Action::GroundStep { samples, .. } = &mut trace[3] {
        samples[0] = Some(sample(1, Some(3)));
    }
    assert!(matches!(replay_scene(SCENE, 8, &trace), Err(e)
        if e.index == 3 && matches!(e.fault, Fault::GroundOutput { expected, actual }
            if expected.update.position.y == 4 && actual.update.position.y == 3)));
}

#[test]
fn ordered_trace_rejects_wrong_missing_and_extra_ground_reads() {
    for (slot, input, index, actual) in [
        (1, Some(sample(2, None)), 4, Some([3, 0])),
        (1, None, 4, Some([3, 0])),
        (2, Some(sample(4, Some(5))), 4, None),
        (0, Some(sample(1, None)), 2, None),
    ] {
        let mut trace = cart_trace();
        if let Action::GroundStep { samples, .. } = &mut trace[index] {
            samples[slot] = input;
        }
        assert!(matches!(replay_scene(SCENE, 8, &trace), Err(e)
            if e.index == index && e.fault == Fault::GroundTerrainTrace { query: slot, expected: input, actual }));
    }
}

#[test]
fn invalid_recorded_ground_profile_is_rejected_before_a_step() {
    let mut trace = cart_trace();
    if let Action::GroundStep { profile, .. } = &mut trace[2] {
        profile.acceleration = 0;
    }
    assert!(matches!(replay_scene(SCENE, 8, &trace), Err(e)
        if e.index == 2 && e.fault == Fault::GroundProfile(InvalidProfile::Acceleration)));
}

#[test]
fn replays_xyz_arrival_with_no_terrain_samples() {
    let target = Position {
        x: A.x,
        y: A.y + 1,
        z: A.z,
    };
    let actions = [
        Action::Register {
            id: 42,
            position: A,
        },
        Action::RouteSpatial {
            id: 42,
            revision: 1,
            goal: target,
        },
        Action::Step {
            id: 42,
            revision: 2,
            sample: None,
        },
    ];
    assert!(matches!(replay(8, &actions), Ok(result)
        if result.arrivals.len() == 1 && result.arrivals[0].position == target));
}
