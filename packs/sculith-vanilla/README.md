# Sculith Vanilla

[한국어](#한국어) · [Server handbook](../../docs/README.md) · [Pack file](sculith-vanilla.scpack)

The base engine includes bows, arrows, shields and zombies. Add pigs or cows with the Sculith Vanilla pack. Both editions share the selection in `server.properties` across all worlds. Players need no extra downloads for these rules.

Both `/summon` and `/execute summon` respect enabled modules, difficulty and plugin cancellation. If the spawn fails, the commands that follow it in the same branch are skipped.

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
| `mob_sheep`, `mob_goat`, `mob_breeze` | One species with its egg, drops and related items or projectiles |
| `livestock` | Cattle, mooshrooms, pigs, sheep, chickens and goats, with breeding supplies and leads |
| `farming` | Seeds, crops, small flowers, hoes, bone meal, composters and dispensers |
| `guardians` | Guardians and elder guardians with eggs and drops |
| `winter` | Frostbite, ice balls, brewing, new blocks and their crafting ingredients |
| `magma_cube` | Magma cubes, their spawn egg and magma cream |
| `villagers` | Villagers and their spawn egg, with trading disabled |
| `villager_trading` | Villagers, merchant screens and goods used by the built-in offers |
| `wandering_trader` | Trading, wandering traders, trader llamas and their goods |
| `magma_cube,villager_trading` | Both selected features, including the required villagers |
| `entity.fox,item.diamond` | Individual entries, without automatically adding related gameplay systems |
| `snowballs,spiders,parched,undead_freezing` | Snowball knockback, spider poison immunity, parched weakness immunity and undead powder snow immunity |
| `tridents,ender_pearls` | Items with their projectile and supporting entity types |

For any spawn egg, replace the suffix `_spawn_egg` with the prefix `mob_`.
For example, `goat_spawn_egg` becomes `mob_goat`. It also enables wheat, goat horns,
buckets and milk. The original `pigs` and `cows` selections stay small.
Use `mob_pig` for a saddle and steering gear or `mob_cow` to milk cows.
To farm crops and raise animals, set `vanilla-modules=farming,livestock`.
The two groups work independently.

## Gameplay modules

Choose the rows you want on one `vanilla-modules=` line, separated by commas.
For the full pack, install the matching file and leave `vanilla-modules=auto`.

| Gameplay | Modules | What the selection adds |
| --- | --- | --- |
| The End | `end_portal,end_cities` | Eyes of Ender, the dragon and end crystals, shulkers, the treasure item pool, elytra and rockets |
| Trial chambers | `trial_chambers` | Encounter mobs, normal and ominous keys, vaults, equipment and rewards |
| Village raids | `raids` | Villagers, raid mobs, ominous bottles, beds and bells. Add `villager_trading` if the villagers should also trade |
| Beekeeping | `mob_bee` | Bees, nests, hives, bottles, shears, campfires and honey products |
| Automation | `redstone` | Pistons, slime and honey blocks, power sources, hoppers, crafters and storage |
| Golems | `mob_copper_golem,mob_iron_golem,mob_snow_golem` | Each golem and its building materials. Copper golems also use copper chests and regular chests |
| Maps | `cartography` | Empty and filled maps, paper, compasses, glass panes and the cartography table. Add `decorations` for item frames. |
| Creepers | `mob_creeper` | Ignition tools, music discs and heads from charged explosions. Enable other mobs separately. |
| Archaeology | `archaeology` | Brush, suspicious sand and gravel, pottery sherds and excavation loot |
| Equipment upgrades | `smithing` | Smithing table, templates, trim materials, armour and netherite upgrades |
| Fishing | `fishing` | Rod, bobber, fish, junk and open-water treasure |
| Axolotls | `mob_axolotl` | Axolotls, tropical fish and buckets for feeding, capture and release |
| Bartering | `mob_piglin` | Piglins, gold ingots and barter rewards |
| The deep dark | `mob_warden` | Warden, sculk sensors, shrieker, catalyst, sculk and wool |
| Wither | `mob_wither` | Soul sand, soul soil, wither skeleton skulls, its projectiles, the nether star and beacon ingredients |

For both kinds of item frame, include `decorations`. Other groups include
`archery`, `boats`, `brewing`, `explosives` and `minecarts`.
Two summonable mobs without eggs are available as `mob_giant` and `mob_illusioner`.
Use `--check` for the resolved list. Each module in the [pack file](sculith-vanilla.scpack)
lists its content and any `requires` dependencies. Modules select content across
the server. They do not change where structures generate.

`all` and explicit selections require the file. With `auto`, a missing file starts the base engine, but an invalid file fails the check. Use each selector once. For a minimal custom server, choose modules before the first start. A single item selector only adds that item. For example, use `tridents` to enable both the item and the thrown entity. World settings such as `spawn-mobs` continue to apply.

## Full pack defaults

With the pack installed, `auto` and `all` use the same rules for both editions. Extended Poison and Regeneration potions last 90 seconds before splash, cloud or arrow scaling. New cows and sheep use movement speeds of 0.20 and 0.23. New primary worlds start with `max_entity_cramming` set to 24. The base engine and selective module lists keep the Bedrock defaults for these settings.

An unopened igloo chest has a 30% chance to contain the Flurry disc. Chiseled soulshale can appear in ancient city chests. Existing items stay in place when you update the pack.

With `vanilla-modules=all`, both editions use Java weapon damage, attack recovery, Strength, Weakness and sword sweeps. Switching to a different item type resets the charge. A fully charged diamond sword deals 7 damage before armor, or 10 with Sharpness V. The core and partial packs keep their existing melee rules.

Surface slimes spawn in swamps and mangrove swamps at Y 51–69 when light and moon phase permit. With the full pack, named time markers advance the world clock. Numeric times set it directly. `/fillbiome` also respects individual block boundaries.

With natural regeneration on, a wounded player at 20 food recovers up to 1 health point every 10 ticks while saturation lasts. At 18 or more food, slower recovery restores 1 point every 80 ticks when fast healing is unavailable.

The full pack counts natural monsters for each player simulating their chunk. Commands, spawners, fixed structure occupants and ordinary plugin summons leave natural spawn slots free. The server keeps the previous behavior for older mobs without a recorded source.

The server preserves saved rules, custom potion effects and saved mob attributes. To opt an existing world into crowding damage, run `/gamerule minecraft:max_entity_cramming 24` in that world. A value of `0` disables it.

## Changing an existing world

To keep pigs and cows, install the matching pack. Both are included in `auto` and `all` with the pack installed. For a custom list, add only the missing names. Use `vanilla-modules=pigs,cows` to select just those two modules. Trading modules can enable meat or leather as trade goods independently of the animals.

Test on a copy first. With the server stopped, set `vanilla-modules=none` to disable the pack. With `auto`, moving the file out of `packs` has the same effect. Reinstall the same pack and restore the previous selection to enable those entries again. Keep a matching backup of the engine, pack and world for rollback. The Minecraft `datapack` command manages world data separately.

The pack selects registered server content. It does not renumber network or save IDs. A disabled mob and its passengers stay in the saved chunk until the whole group can load. Previously saved inventory stacks can remain visible. Java builds part of the creative interface locally, so a disabled entry may still be visible there. Sculith checks the request before creating an item.

## Current scope

The catalogue covers 163 entity types and 1,686 item IDs in the current engine, including internal entries. Availability does not guarantee complete AI, recipes, generation or visual parity. The underlying terrain generator, block registries and plugin API remain shared. Client versions and newer content are tracked in [compatibility](../../docs/compatibility.md).

## 한국어

기본 구동기에는 활, 화살, 방패, 좀비가 포함됩니다. 돼지와 소는 바닐라 팩에서 각각 켤 수 있습니다. 설정은 두 에디션과 모든 월드에 공통으로 적용됩니다. 게임 앱에 리소스팩을 따로 설치할 필요는 없습니다.

`/summon`과 `/execute summon`은 활성 모듈과 난이도, 플러그인의 소환 취소를 확인합니다. 소환이 실패하면 해당 분기의 후속 명령은 실행되지 않습니다.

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
| 양, 밀, 가위, 염료, 색깔별 양털과 양고기 | `vanilla-modules=mob_sheep` |
| 염소, 염소 뿔, 밀, 양동이와 우유 | `vanilla-modules=mob_goat` |
| 브리즈, 생성 알, 돌풍구와 브리즈 막대기 | `vanilla-modules=mob_breeze` |
| 돼지, 소, 버섯소, 양, 닭, 염소와 번식용 먹이 | `vanilla-modules=livestock` |
| 농작물, 작은 꽃, 괭이, 뼛가루, 퇴비통과 발사기 | `vanilla-modules=farming` |
| 가디언과 엘더 가디언, 생성 알과 전리품 | `vanilla-modules=guardians` |
| 프로스트바이트, 얼음 공, 양조, 새 블록과 제작 재료 | `vanilla-modules=winter` |
| 마그마 큐브, 생성 알, 마그마 크림 | `vanilla-modules=magma_cube` |
| 주민과 생성 알, 거래 제외 | `vanilla-modules=villagers` |
| 주민과 거래 기능 추가 | `vanilla-modules=villager_trading` |
| 마그마 큐브와 주민 거래를 함께 추가 | `vanilla-modules=magma_cube,villager_trading` |
| 여우와 다이아몬드만 추가 | `vanilla-modules=entity.fox,item.diamond` |

`all` 또는 모듈 목록을 쓰려면 팩 파일이 필요합니다. `auto`에서는 파일이 없으면 기본 엔진으로 시작하고, 파일이 잘못되면 검사에 실패합니다.

서버와 같은 버전의 팩을 설치하면 `auto`와 `all`에 돼지와 소가 모두 포함됩니다. 모듈 목록을 쓰고 있다면 `pigs`와 `cows` 중 빠진 이름만 추가하세요. 이름을 중복해서 쓰면 검사가 실패합니다. 두 모듈만 쓰려면 `vanilla-modules=pigs,cows`로 설정하세요. 주민 거래에서 쓰는 고기나 가죽은 동물을 끈 상태에서도 거래 모듈이 활성화할 수 있습니다.

생물이나 아이템 하나만 고르면 연관된 행동까지 모두 켜지지는 않습니다. 예를 들어 삼지창을 던지려면 `tridents`로 아이템과 투사체를 함께 켜세요. 팩을 해제해도 저장된 아이템이 보일 수 있습니다. 비활성화된 몹이 탄 탈것은 탑승 관계를 보존하기 위해 함께 보관됩니다. 원래 팩과 설정으로 다시 시작하면 복원할 수 있습니다.

생성 알이 있는 몹은 생성 알 ID 뒤의 `_spawn_egg`를 떼고 앞에 `mob_`을 붙이면 됩니다.
예를 들어 `goat_spawn_egg`는 `mob_goat`입니다. `pigs`와 `cows`의 구성은 그대로 유지됩니다.
돼지를 타고 조종하려면 `mob_pig`, 소의 젖을 짜려면 `mob_cow`를 켜세요.
농사와 축산을 함께 쓰려면 한 줄에 `vanilla-modules=farming,livestock`을 적으세요.

활과 쇠뇌는 `archery`, 배와 광산 수레는 `boats`와 `minecarts`,
양조는 `brewing`, 장식은 `decorations`, 폭발물은 `explosives`에 묶여 있습니다.

| 즐길 콘텐츠 | 모듈 | 함께 켜지는 항목 |
| --- | --- | --- |
| 엔드 탐험 | `end_portal,end_cities` | 엔더의 눈, 엔더 드래곤, 엔드 수정, 셜커, 엔드 도시 보물 목록, 겉날개와 폭죽 |
| 시련의 회당 | `trial_chambers` | 시련 몹, 일반·불길한 열쇠와 금고, 장비와 보상 |
| 마을 습격 | `raids` | 주민, 습격에 등장하는 몹, 불길한 병, 침대와 종. 주민과 거래하려면 `villager_trading`도 추가하세요 |
| 양봉 | `mob_bee` | 벌, 벌집, 벌통, 유리병, 가위, 모닥불과 꿀 관련 아이템 |
| 자동화 | `redstone` | 피스톤, 슬라임 블록, 꿀 블록, 전원, 호퍼, 자동 제작기와 보관함 |
| 골렘 | `mob_copper_golem,mob_iron_golem,mob_snow_golem` | 각 골렘과 조립 재료. 구리 골렘을 고르면 구리 상자와 일반 상자도 함께 켜집니다 |
| 지도 | `cartography` | 빈 지도와 채운 지도, 종이, 나침반, 유리판, 지도 제작대. 액자에 걸려면 `decorations`도 켜세요. |
| 크리퍼 | `mob_creeper` | 점화 도구, 음반, 충전된 크리퍼의 폭발로 얻는 머리. 다른 몹은 별도로 선택합니다. |
| 고고학 | `archaeology` | 솔, 수상한 모래와 자갈, 도자기 조각과 발굴 전리품 |
| 장비 강화 | `smithing` | 대장장이 작업대, 형판, 장식 재료, 갑옷과 네더라이트 강화 |
| 낚시 | `fishing` | 낚싯대, 찌, 물고기, 쓰레기와 탁 트인 물에서 낚는 보물 |
| 아홀로틀 | `mob_axolotl` | 아홀로틀, 열대어와 먹이 주기·포획·방생에 쓰는 양동이 |
| 물물교환 | `mob_piglin` | 피글린, 금괴와 교환 보상 |
| 깊은 어둠 | `mob_warden` | 워든, 스컬크 감지체, 비명체, 촉매, 스컬크와 양털 |
| 위더 | `mob_wither` | 영혼 모래, 영혼 흙, 위더 스켈레톤 해골, 위더 투사체, 네더의 별과 신호기 재료 |

두 종류의 아이템 액자를 모두 쓰려면 `decorations`를 추가하세요. 모듈을 켜도 구조물 생성 설정은 그대로 유지됩니다.
생성 알이 없는 거인과 환술사는 `mob_giant`와 `mob_illusioner`로 선택합니다.
[팩 파일](sculith-vanilla.scpack)에서 모듈의 `id`를 검색하면 필요한 모듈(`requires`)과 포함 항목을 볼 수 있습니다.
적용 전에 `--check`로 실제로 켜지는 모듈을 확인하세요.

팩을 설치하고 `auto` 또는 `all`로 실행하면 두 에디션에 같은 규칙을 적용합니다. 지속 시간이 연장된 독·재생 물약은 마실 때 90초간 지속됩니다. 새로 생성된 소와 양의 기본 이동 속도는 각각 0.20과 0.23입니다. 새 기본 월드의 몹 밀집 제한은 24로 시작합니다. 팩을 끄거나 일부 모듈만 선택하면 이 항목들은 베드락 기본값을 따릅니다.

아직 열지 않은 이글루 상자에서 30% 확률로 Flurry 음반이 나옵니다. 고대 도시 상자에서는 `chiseled_soulshale`을 얻을 수 있습니다. 팩을 업데이트해도 이미 연 상자의 아이템은 그대로 남습니다.

`vanilla-modules=all`에서는 Java와 Bedrock 모두 Java 기준으로 무기 피해, 공격 재충전, 힘·나약함, 검의 휩쓸기를 계산합니다. 주 손에 다른 종류의 아이템을 들면 공격을 다시 충전합니다. 완전히 충전한 다이아몬드 검이 방어구 없는 대상에게 주는 피해는 7이고 날카로움 V를 붙이면 10입니다. 기본 구동기와 부분 팩은 기존 전투 규칙을 유지합니다.

전체 팩에서는 Y 51~69의 늪지와 맹그로브 늪지에서 달의 위상과 밝기에 따라 슬라임이 생성됩니다. `/time set night`는 다음 밤까지 시간을 진행하고, 숫자를 지정하면 해당 시각으로 바로 설정합니다. `/fillbiome`은 지정한 블록만 바꿉니다.

자연 회복이 켜져 있고 허기가 20이면 포화도가 남아 있는 동안 10틱마다 체력을 최대 1 회복합니다. 빠른 회복 조건을 벗어나도 허기가 18 이상이면 80틱마다 체력을 1 회복합니다.

전체 팩에서는 몬스터가 있는 청크를 처리하는 플레이어마다 자연 생성 한도를 계산합니다. 명령어와 스포너로 소환한 몬스터, 구조물에 미리 배치된 몬스터, 플러그인이 기본 방식으로 소환한 몬스터는 이 한도에서 제외합니다. 기존 월드에서 생성 경로가 기록되지 않은 몬스터는 이전처럼 집계합니다.

기존 월드에 저장된 규칙과 몹의 속성, 직접 지정한 물약 효과는 유지합니다. 기존 월드에서 몹 밀집 피해를 켜려면 해당 월드에서 `/gamerule minecraft:max_entity_cramming 24`를 실행하세요. 값을 `0`으로 두면 피해가 꺼집니다.

전체 적용은 현재 엔진에 등록된 콘텐츠를 모두 사용한다는 뜻입니다. 몹의 AI, 제작법, 월드 생성, 버전별 차이와 실제 게임 화면 검증 범위는 [지원 현황](../../docs/compatibility.md)에서 확인하세요.
