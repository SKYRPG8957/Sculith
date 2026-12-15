# Loaded-terrain hierarchical path candidates

Native plugins can use a reusable routing snapshot for indoor routes,
decorative carts, and generic builders. This first slice is deliberately a
single flat feet height. It is not a change to vanilla mob navigation.

```rust
use sculith_util::hierarchical_path::RouteBounds;

let bounds = RouteBounds::new([-16, -16], 48, 48)?;
let survey = world.capture_loaded_route(bounds, 65)?;
let candidate = survey.plan_candidate(world, [0, 0], [24, 12])?;
// candidate.points contains four-connected [x, z] points at survey.feet_y().
```

Capture is bounded to 64×64 cells and probes at most three blocks per cell:
a solid full-cube floor, plus air at feet and head height. Missing chunks or
busy block reads are unknown, not air. Capture never loads or generates
chunks. Run the optional capture on a plugin/worker outside the main tick;
it can make up to 12,288 already-loaded block probes. The reusable snapshot
does not keep chunks alive.

The planner divides the grid into 8×8 sectors. It labels separate connected
components inside a sector, then connects those components only where a
known cardinal border crossing exists. It first searches that component
graph and then refines each selected portal segment into individual cells.
Deterministic portal selection need not yield the globally shortest route.
`NoKnownRoute` is not proof that a larger, loaded, or more capable navigation
search cannot reach the destination.

Loaded chunk identities and palette generations are checked together
before the candidate is returned. Unload, replacement, an edited palette,
or lock contention can invalidate a snapshot; rebuild rather than guessing.
`is_current` is only a point-in-time check. A caller performing movement
needs its own authoritative collision and revision checks. The candidate
does not model hazards, slopes, swimming, entity sizes, dynamic obstacles
or world-border rules besides the hard coordinate bound. The adapter
does not move native actors or invoke game AI.
