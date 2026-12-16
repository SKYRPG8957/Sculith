# Vanilla upstream triage

Treat the [Kabocha ledger](https://github.com/ArkFlame/Kabocha/blob/master/docs/LEDGER.tsv)
and its pinned [upstream audit](https://github.com/ArkFlame/Kabocha/commit/d639257a0e1d6ec009ab0659a27cea1ffb502a7c)
as indexes, not compatibility test evidence or dependencies. Prefer the newest
verified source of a specific fix, preserve its license and authorship, and check
that the issue is present in Sculith before porting it.

| Case | Sculith action |
| --- | --- |
| [Pumpkin #3807](https://github.com/Pumpkin-MC/Pumpkin/pull/3807), listed as done in Kabocha | Skip a direct port: Sculith's command already calls `load_block_entity_nbt`. This does not establish every `/data` edge case. |
| [Pumpkin #4885](https://github.com/Pumpkin-MC/Pumpkin/pull/4885), listed in Kabocha's audit | Adapt the top-rim shape check for rails; it changes no region scheduler or write path. A GameTest covers support changing from stone to hopper to leaves. |
| [Pumpkin #4991](https://github.com/Pumpkin-MC/Pumpkin/pull/4991) and [#4974](https://github.com/Pumpkin-MC/Pumpkin/pull/4974) | Compare player-visible boat placement and Wither behavior before porting: Sculith already has placement and boss code. Do not treat file presence as parity. |
| [Pumpkin #4995](https://github.com/Pumpkin-MC/Pumpkin/pull/4995) | Use the cases as test inputs; check piston/sculk effects and tick ordering at region boundaries before any production patch. |

Never merge a fork or replace shared engine modules wholesale. Region ownership,
save formats, optional feature switches and the Sculith plugin/LOD/virtualization
interfaces remain Sculith's. Start with independently testable block and item
mechanics before changes that span chunks or alter timing.
