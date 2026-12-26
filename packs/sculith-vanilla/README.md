# Sculith Vanilla

[한국어](#한국어) · [Server handbook](../../docs/README.md) · [Pack file](sculith-vanilla.scpack)

The base engine includes bows, arrows, shields and zombies. Add pigs or cows with the Sculith Vanilla pack. Both editions share the selection in `server.properties` across all worlds. Players need no extra downloads for these rules.

## Installation

1. Use [Windows x64](https://github.com/SKYRPG8957/Sculith/releases/latest) or a build that reports `Sculith content` with `--check`.
2. Stop the server. Back up your worlds, player data, plugins, properties and existing packs together.
3. Create `packs` next to the executable and copy `sculith-vanilla.scpack` from the same release into it. For a source build, use [the pack from the same checkout](sculith-vanilla.scpack). The path is `packs/sculith-vanilla.scpack` even if your world has a different name.
4. Set one `vanilla-modules` line in `server.properties`. The default is `auto` when the line is absent.
5. From the server folder, run `.\sculith.exe --check` on Windows or `./sculith --check` on Linux. Check the counts and module list in `Sculith content`, then start normally. Restart after each change.

| `vanilla-modules` value | Effect |
| --- | --- |
| `auto` | Base engine without a pack, entire catalogue when the file is present |
| `none` | Base engine even with a pack installed |
| `all` | Require the pack and enable the entire catalogue |
| `pigs` | Pigs, their spawn egg and raw and cooked porkchops |
| `cows` | Cows, their spawn egg, beef, steak and leather |
| `magma_cube` | Magma cubes, their spawn egg and magma cream |
| `villagers` | Villagers and their spawn egg, with trading disabled |
| `villager_trading` | Villagers, merchant screens and goods used by the built-in offers |
| `wandering_trader` | Trading, wandering traders, trader llamas and their goods |
| `magma_cube,villager_trading` | Both selected features, including the required villagers |
| `entity.fox,item.diamond` | Individual entries, without automatically adding related gameplay systems |
| `snowballs,spiders,parched,undead_freezing` | Snowball knockback, spider poison immunity, parched weakness immunity and undead powder snow immunity |
| `tridents,ender_pearls` | Items with their projectile and supporting entity types |

`all` and explicit selections require the file. With `auto`, a missing file starts the base engine, but an invalid file fails the check. Use each selector once. For a minimal custom server, choose modules before the first start. A single item selector only adds that item. For example, use `tridents` to enable both the item and the thrown entity. World settings such as `spawn-mobs` continue to apply.

## Changing an existing world

To keep pigs and cows, install the matching pack. Both are included in `auto` and `all` with the pack installed. For a custom list, add only the missing names. Use `vanilla-modules=pigs,cows` to select just those two modules. Trading modules can enable meat or leather as trade goods independently of the animals.

Test on a copy first. With the server stopped, set `vanilla-modules=none` to disable the pack. With `auto`, moving the file out of `packs` has the same effect. Reinstall the same pack and restore the previous selection to enable those entries again. Keep a matching backup of the engine, pack and world for rollback. The Minecraft `datapack` command manages world data separately.

The pack selects registered server content. It does not renumber network or save IDs. A disabled mob and its passengers stay in the saved chunk until the whole group can load. Previously saved inventory stacks can remain visible. Java builds part of the creative interface locally, so a disabled entry may still be visible there. Sculith checks the request before creating an item.

## Current scope

The catalogue covers 163 entity types and 1,686 item IDs in the current engine, including internal entries. Availability does not guarantee complete AI, recipes, generation or visual parity. The underlying terrain generator, block registries and plugin API remain shared. Client versions and newer content are tracked in [compatibility](../../docs/compatibility.md).

## 한국어

기본 구동기에는 활, 화살, 방패, 좀비가 포함됩니다. 돼지와 소는 바닐라 팩에서 각각 켤 수 있습니다. 설정은 두 에디션과 모든 월드에 공통으로 적용됩니다. 게임 앱에 리소스팩을 따로 설치할 필요는 없습니다.

1. 서버를 멈추고 월드, 플레이어 데이터, 설정, 플러그인과 팩을 함께 백업하세요. 기존 월드는 복사본으로 먼저 시험하세요.
2. 실행 파일 옆에 `packs` 폴더를 만들고 같은 릴리스의 Assets에서 받은 `sculith-vanilla.scpack`을 넣으세요. 소스에서 빌드했다면 같은 커밋의 [팩 파일](sculith-vanilla.scpack)을 사용하세요. 최종 경로는 `packs/sculith-vanilla.scpack`입니다.
3. `server.properties`에서 아래 예시 중 하나를 골라 한 줄만 설정하세요.
4. 서버 폴더에서 Windows는 `.\sculith.exe --check`, Linux는 `./sculith --check`를 실행하세요. `Sculith content`의 항목 수와 모듈 목록을 확인한 뒤 서버를 시작하세요. 설정을 바꾸면 재시작해야 합니다.

| 원하는 구성 | 설정 |
| --- | --- |
| 파일을 넣으면 전체 적용, 빼면 기본 엔진 | `vanilla-modules=auto` |
| 파일을 둔 채 기본 엔진만 실행 | `vanilla-modules=none` |
| 팩 전체 적용, 파일이 없으면 시작 차단 | `vanilla-modules=all` |
| 돼지, 생성 알, 생돼지고기와 익힌 돼지고기 | `vanilla-modules=pigs` |
| 소, 생성 알, 생소고기와 스테이크, 가죽 | `vanilla-modules=cows` |
| 마그마 큐브, 생성 알, 마그마 크림 | `vanilla-modules=magma_cube` |
| 주민과 생성 알, 거래 제외 | `vanilla-modules=villagers` |
| 주민과 거래 기능 추가 | `vanilla-modules=villager_trading` |
| 마그마 큐브와 주민 거래를 함께 추가 | `vanilla-modules=magma_cube,villager_trading` |
| 여우와 다이아몬드만 추가 | `vanilla-modules=entity.fox,item.diamond` |

`all` 또는 모듈 목록을 쓰려면 팩 파일이 필요합니다. `auto`에서는 파일이 없으면 기본 엔진으로 시작하고, 파일이 잘못되면 검사에 실패합니다.

서버와 같은 버전의 팩을 설치하면 `auto`와 `all`에 돼지와 소가 모두 포함됩니다. 모듈 목록을 쓰고 있다면 `pigs`와 `cows` 중 빠진 이름만 추가하세요. 이름을 중복해서 쓰면 검사가 실패합니다. 두 모듈만 쓰려면 `vanilla-modules=pigs,cows`로 설정하세요. 주민 거래에서 쓰는 고기나 가죽은 동물을 끈 상태에서도 거래 모듈이 활성화할 수 있습니다.

생물이나 아이템 하나만 고르면 연관된 행동까지 모두 켜지지는 않습니다. 예를 들어 삼지창을 던지려면 `tridents`로 아이템과 투사체를 함께 켜세요. 팩을 해제해도 저장된 아이템이 보일 수 있습니다. 비활성화된 몹이 탄 탈것은 탑승 관계를 보존하기 위해 함께 보관됩니다. 원래 팩과 설정으로 다시 시작하면 복원할 수 있습니다.

전체 적용은 현재 엔진에 등록된 콘텐츠를 모두 사용한다는 뜻입니다. 모든 몹의 AI, 제작법, 월드 생성, 신규 버전 콘텐츠와 실제 게임 화면의 호환 여부는 [지원 현황](../../docs/compatibility.md)에서 확인하세요.
