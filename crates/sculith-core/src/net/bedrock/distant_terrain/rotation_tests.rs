use super::*;
use sculith_world::cylindrical_chunk_iterator::Cylindrical;
use std::num::NonZeroU8;

fn at(x: i32, z: i32, radius: NonZeroU8) -> View {
    View::from_chunk_view(Cylindrical::new(Vector2::new(x, z), radius), radius, 12)
}

const TWO: NonZeroU8 = NonZeroU8::MIN.saturating_add(1);
const GRASS: Surface = Surface { y: 64, material: 1 };

#[test]
fn isolated_players_keep_their_last_tiles_between_survey_turns() {
    let mut turns = Rotation::default();
    let views: Vec<_> = (-50..50).map(|n| at(n * 32 + 16, 16, TWO)).collect();
    let requests: Vec<_> = views.iter().flat_map(|&v| v.regions()).collect();
    assert_eq!(requests.len(), 100);
    let mut shown: Vec<_> = views.iter().map(|_| Presented::default()).collect();
    for _ in 0..11 {
        let active = turns.select(requests.clone(), |_| false);
        assert_eq!(active.len(), REGION_LIMIT);
        // Each player has one known flat column three chunks east.
        let rows: Atlas = active
            .iter()
            .map(|&((x, _), _)| ((x * 32 + 19, 16), [Some(GRASS); 5]))
            .collect();
        for (&view, state) in views.iter().zip(&mut shown) {
            let fresh = view.select(&rows);
            let wanted = state
                .retain_deferred(1, view, &fresh, |_| true)
                .unwrap_or(fresh);
            if !state.tiles.is_empty() {
                assert_eq!(wanted.len(), 4);
                assert!(
                    wanted
                        .iter()
                        .all(|(tile, s)| state.tiles.get(tile) == Some(&(1, *s)))
                );
            }
            state.tiles = wanted.into_iter().map(|(tile, s)| (tile, (1, s))).collect();
        }
    }
    assert!(shown.iter().all(|state| state.tiles.len() == 4));
}

#[test]
fn deferred_tiles_leave_on_epoch_change_real_terrain_or_a_new_horizon() {
    let mut shown = Presented::default();
    let tile = Tile {
        x: 48,
        z: 0,
        width: 8,
    };
    shown.tiles.insert(tile, (4, GRASS));
    let view = at(0, 0, TWO);
    let blank = Tiles::new();
    assert_eq!(
        shown.retain_deferred(4, view, &blank, |_| true),
        Some(Tiles::from([(tile, GRASS)]))
    );
    assert!(shown.retain_deferred(5, view, &blank, |_| true).is_none());
    assert!(shown.retain_deferred(4, view, &blank, |_| false).is_none());
    for changed in [
        at(1, 0, TWO),
        at(0, 0, TWO.saturating_add(1)),
        at(-20, 0, TWO),
    ] {
        assert!(
            shown
                .retain_deferred(4, changed, &blank, |_| true)
                .is_none()
        );
    }
    let wider = at(0, 0, TWO.saturating_add(2));
    let far = Tile {
        x: -224,
        z: 0,
        width: 32,
    };
    shown.tiles = BTreeMap::from([(far, (4, GRASS))]);
    assert!(shown.retain_deferred(4, wider, &blank, |_| true).is_some());
    assert!(shown.retain_deferred(4, view, &blank, |_| true).is_none());
    let child = Tile {
        x: -208,
        z: 16,
        width: 16,
    };
    assert!(
        shown
            .retain_deferred(4, wider, &Tiles::from([(child, GRASS)]), |_| true)
            .is_none()
    );
}

#[test]
fn deferred_and_current_tiles_share_one_device_budget() {
    let view = at(0, 0, TWO);
    let mut state = Presented::default();
    let mut fresh = Tiles::new();
    for i in 0..12 {
        let tile = Tile {
            x: -48 + i * 8,
            z: 48,
            width: 8,
        };
        state.tiles.insert(tile, (2, GRASS));
        fresh.insert(Tile { z: -48, ..tile }, GRASS);
    }
    let merged = state.retain_deferred(2, view, &fresh, |_| true);
    assert_eq!(merged.as_ref().map(Tiles::len), Some(view.budget));
}

#[test]
fn busy_edits_cannot_block_live_samples_even_when_only_one_fits() {
    let mut survey = Survey::default();
    let mut none = Vec::new();
    survey.select_live(&mut none);
    assert!(none.is_empty());
    for count in [1, 8, 13, 48] {
        let all: Vec<_> = (0..count).map(|i| (i >= 12, i % 4, (i - 17, -i))).collect();
        let mut served = HashSet::new();
        for _ in 0..all.len() {
            let mut batch = all.clone();
            batch.reverse();
            survey.select_live(&mut batch);
            assert_eq!(batch.len(), all.len().min(LIVE_SAMPLES));
            let first = batch[0];
            served.insert(first.2);
            let mut priority = all.clone();
            priority.retain(|sample| *sample != first);
            priority.sort_unstable();
            priority.truncate(LIVE_SAMPLES - 1);
            assert_eq!(&batch[1..], priority.as_slice());
        }
        assert_eq!(served.len(), all.len());
    }
}
