# Sculith Vanilla

[한국어](#한국어) · [Compatibility](../../docs/compatibility.md)

Add these Java 26.4 rules to a Sculith world. Both editions share the same rules. Use the engine build that includes this pack's gameplay tags. Windows Alpha 4 predates them.

| Action | With the pack enabled |
| --- | --- |
| Throw a snowball at a player | Pushes the player without taking health. PvP, knockback, invulnerability and shields still apply. |
| Trap an undead mob in powder snow | The mob is immune to freezing. Polar bears and snow golems keep their existing immunity. |
| Apply poison to a spider or cave spider | The effect is rejected. |
| Apply weakness to a parched | The effect is rejected. |

This early pack uses existing item and entity IDs. It does not yet include the Frostbite mob, ice balls, ice caves or the full survival ruleset.

## Installation

1. Run `stop`, wait for the save, then back up the server directory and any externally configured worlds.
2. Copy the `sculith-vanilla` folder into `<level-name>/datapacks/`. With the default world, check that `world/datapacks/sculith-vanilla/pack.mcmeta` exists. Extract ZIP files before copying. The server reads the pack from its primary world.
3. Start the same server executable. Use these console commands in order.

```text
datapack list available
datapack enable "file/sculith-vanilla"
datapack list enabled
```

Check the console for a successful load of `sculith-vanilla` with four tags. If the pack is missing, check the active world path and remove any extra directory between `sculith-vanilla` and `pack.mcmeta`.

## Verify and remove

On a test world with PvP and knockback enabled, have two survival players take turns hitting each other with a snowball on level ground. Confirm movement with no loss of health. Face the other player and block with a shield, then repeat. The shield should prevent the push. Restart and check `datapack list enabled`.

To restore the base rule, run `datapack disable "file/sculith-vanilla"` and check `datapack list enabled`. Leave the built-in `vanilla` entry alone. To remove the files, stop the server first and remove only the `sculith-vanilla` directory. This version stores no extra world data.

## 한국어

개발용 Sculith에 추가하는 선택 팩입니다. 같은 실행 파일과 월드를 유지하면서 두 에디션에 Java 26.4의 일부 생존 규칙을 적용합니다. Windows Alpha 4에서는 동작하지 않습니다.

- 눈덩이에 맞은 플레이어는 체력을 잃지 않고 밀려납니다. 방패로 막을 수 있고 서버의 PvP 설정도 적용됩니다.
- 언데드 몹은 가루눈에서 얼지 않습니다.
- 거미와 동굴 거미는 독에, 파치드(`parched`)는 나약함에 면역입니다.

새 몹과 블록, 얼음 동굴 등 나머지 바닐라 콘텐츠는 아직 포함되지 않습니다.

1. 콘솔에서 `stop`을 입력하고 저장이 끝나면 서버와 외부 월드를 백업합니다.
2. 압축을 풀어 기본 월드 기준 `world/datapacks/sculith-vanilla/pack.mcmeta` 경로가 되도록 복사합니다. 월드 이름을 바꿨으면 `world` 대신 해당 폴더를 사용합니다.
3. 기존 서버를 실행하고 `datapack enable "file/sculith-vanilla"`를 입력합니다. `datapack list enabled`로 활성화를 확인합니다.
4. PvP와 넉백을 켠 테스트 월드에서 Java와 Bedrock 생존 플레이어가 번갈아 눈덩이를 던져 보세요. 방패를 들고 정면에서 막은 경우와 비교하고 재시작 후에도 팩이 활성화되는지 확인합니다.
5. 기본 동작으로 돌아가려면 `datapack disable "file/sculith-vanilla"`를 입력합니다. 파일까지 지우려면 서버를 종료하고 이 팩의 폴더만 삭제합니다. 내장 `vanilla` 항목은 그대로 둡니다.
