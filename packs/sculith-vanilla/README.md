# Sculith Vanilla

[한국어](#한국어) · [Server handbook](../../docs/README.md) · [Pack file](sculith-vanilla.scpack)

Sculith starts with a small set of server building blocks, including bows, arrows, shields, zombies, pigs and cows. Install Sculith Vanilla once and choose the content you want in `server.properties`. Both editions share the selection across all worlds. Players need no extra downloads for these rules.

## Installation

1. Use a build that reports `Sculith content` with `--check`. Windows Alpha 4 predates this feature.
2. Stop the server. Back up your worlds, player data, plugins, properties and existing packs together.
3. Create `packs` next to the executable and copy [sculith-vanilla.scpack](sculith-vanilla.scpack) into it. The path is `packs/sculith-vanilla.scpack` even if your world has a different name.
4. Set one `vanilla-modules` line in `server.properties`. The default is `auto` when the line is absent.
5. Run `.\sculith.exe --check` on Windows or `./sculith --check` on Linux. Check the counts and module list, then start normally. Restart after each change.

| `vanilla-modules` value | Effect |
| --- | --- |
| `auto` | Base engine without a pack, entire catalogue when the file is present |
| `none` | Base engine even with a pack installed |
| `all` | Require the pack and enable the entire catalogue |
| `magma_cube` | Magma cubes, their spawn egg and magma cream |
| `villagers` | Villagers and their spawn egg, with trading disabled |
| `villager_trading` | Villagers, merchant screens and goods used by the built-in offers |
| `wandering_trader` | Trading, wandering traders, trader llamas and their goods |
| `magma_cube,villager_trading` | Both selected features, including the required villagers |
| `entity.fox,item.diamond` | Individual entries, without automatically adding related gameplay systems |
| `snowballs,spiders,parched,undead_freezing` | Snowball knockback, spider poison immunity, parched weakness immunity and undead powder snow immunity |
| `tridents,ender_pearls` | Items with their projectile and supporting entity types |

Use `all` when a missing file should stop the server. For a minimal custom server, choose modules before the first start. A single item selector only adds that item. For example, use `tridents` to enable both the item and the thrown entity. World settings such as `spawn-mobs` continue to apply.

## Changing an existing world

Test on a copy first. With the server stopped, set `vanilla-modules=none` to disable the pack. With `auto`, moving the file out of `packs` has the same effect. Reinstall the same pack and restore the previous selection to enable those entries again. Keep a matching backup of the engine, pack and world for rollback. The Minecraft `datapack` command manages world data separately.

The pack selects registered server content. It does not renumber network or save IDs. A disabled mob and its passengers stay in the saved chunk until the whole group can load. Previously saved inventory stacks can remain visible. Java builds part of the creative interface locally, so a disabled entry may still be visible there. Sculith checks the request before creating an item.

## Current scope

The catalogue covers 161 entity types and 1,658 item IDs in the current engine, including internal entries. Availability does not guarantee complete AI, recipes, generation or visual parity. The underlying terrain generator, block registries and plugin API remain shared. Client versions and newer content are tracked in [compatibility](../../docs/compatibility.md).

## 한국어

기본 구동기에는 활, 화살, 방패, 좀비, 돼지, 소 등 서버 제작에 필요한 기능이 들어 있습니다. 같은 실행 파일에 서버용 콘텐츠 팩을 추가하면 두 에디션과 모든 월드에 같은 선택이 적용됩니다. 게임 앱에 리소스팩을 따로 설치할 필요는 없습니다.

1. 서버를 멈추고 월드, 플레이어 데이터, 설정, 플러그인과 팩을 함께 백업하세요. 기존 월드는 복사본으로 먼저 시험하세요.
2. 실행 파일 옆에 `packs` 폴더를 만들고 [전용 팩 파일](sculith-vanilla.scpack)을 넣으세요. 최종 경로는 `packs/sculith-vanilla.scpack`입니다.
3. `server.properties`에서 아래 예시 중 하나를 골라 한 줄만 설정하세요.
4. Windows는 `.\sculith.exe --check`, Linux는 `./sculith --check`로 적용될 항목을 확인하고 서버를 시작하세요. 설정을 바꾸면 재시작해야 합니다. Windows Alpha 4는 이 형식을 지원하지 않습니다.

| 원하는 구성 | 설정 |
| --- | --- |
| 파일을 넣으면 전체 적용, 빼면 기본 엔진 | `vanilla-modules=auto` |
| 파일을 둔 채 기본 엔진만 실행 | `vanilla-modules=none` |
| 팩 전체 적용, 파일이 없으면 시작 차단 | `vanilla-modules=all` |
| 마그마 큐브만 추가 | `vanilla-modules=magma_cube` |
| 거래 없이 주민만 추가 | `vanilla-modules=villagers` |
| 주민과 거래 기능 추가 | `vanilla-modules=villager_trading` |
| 마그마 큐브와 주민 거래를 함께 추가 | `vanilla-modules=magma_cube,villager_trading` |
| 여우와 다이아몬드만 추가 | `vanilla-modules=entity.fox,item.diamond` |

생물이나 아이템 하나만 고르면 연관된 행동까지 모두 켜지지는 않습니다. 예를 들어 삼지창을 던지려면 `tridents`로 아이템과 투사체를 함께 켜세요. 팩을 해제해도 저장된 아이템이 보일 수 있습니다. 비활성화된 몹이 탄 탈것은 탑승 관계를 보존하기 위해 함께 보관됩니다. 원래 팩과 설정으로 다시 시작하면 복원할 수 있습니다.

전체 적용은 현재 엔진에 등록된 콘텐츠를 모두 사용한다는 뜻입니다. 모든 몹의 AI, 제작법, 월드 생성, 신규 버전 콘텐츠와 실제 게임 화면의 호환 여부는 [지원 현황](../../docs/compatibility.md)에서 확인하세요.
