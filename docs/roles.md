# Server roles

[한국어](#한국어) · [Server handbook](README.md)

Sculith 0.2.4 and later read roles from `server.properties` at startup. Run `--build-revision` to check the installed build.

## Give a player access to tick diagnostics

1. Keep online authentication enabled on each active listener. Use direct connections. Java also needs encryption. Start the server, have the player join and run `list uuids` in the **server console**. Check the name and edition with the player.
2. Type `stop`, wait for exit and back up `server.properties`. From the server directory run `./sculith --list-permissions` or `.\sculith.exe --list-permissions`. This lists built-in permission names and defaults for this configuration. It does not load plugins or read player saves.
3. Add the following two lines to `server.properties`, replacing the example UUID with the verified login UUID.

```properties
engine.roles.monitor.members=["765ed801-643b-4e74-96fe-f7f3d6e56ed6"]
engine.roles.monitor.allow=["sculith:command.tps"]
```

4. Run `./sculith --check` or `.\sculith.exe --check`. Restart, then have the player try `/tps detail` and `/tps true`. Use `/tps false` to hide the action bar. The role does not grant OP. Check a second player without the role as a control.
5. To revoke access, remove the player's UUID or delete the entire role if they were its last member. Check and restart again. Existing OP or plugin grants may still give that player access.

## Delegate building at spawn

The `sculith:spawn.build` node bypasses the existing `spawn-protection` check. It defaults to OP level 4. Grant it to a separate group if builders should be able to edit protected spawn blocks without administrative commands.

```properties
engine.roles.builders.members=["88614056-48a6-418f-81fd-5ff6ff75a180"]
engine.roles.builders.allow=["sculith:spawn.build"]
```

This covers player actions that check spawn protection, including ordinary block placement and breaking. It does not protect arbitrary claims, chests or the entire save from commands, explosions, fluids or plugins. A radius of zero disables spawn protection.

## Build above a deny block

In 0.2.5 and later, grant `sculith:world.builder` to bypass [allow and deny blocks](worlds.md#allow-and-deny-blocks). The default is operator level 4. Grant `sculith:spawn.build` separately to build inside spawn protection.

## Rules and precedence

- A role name uses letters, digits, underscores or hyphens. Supply a nonempty list of distinct login UUIDs and at least one permission in `allow` or `deny`. A login can belong to multiple roles. [Linked profiles](player-links.md) still have separate permissions.
- Use exact, current permission names. A grant on a parent node gives no access to child nodes. Wildcards and repeated nodes within one role fail the settings check. Unknown but syntactically valid names can be plugin permissions, so check spelling and test the action.
- A denial such as `engine.roles.monitor.deny=["minecraft:command.ban"]` wins over grants from other roles. Runtime plugin attachments take priority over roles. Roles take priority over the registered default. Command permission events can change the result. The spawn guard uses the attachment and role lookup directly while handling block edits.
- An enabled proxy or unauthenticated listener prevents startup with roles configured. Explicit local `--offline` sessions ignore all roles, including denials. Restrict offline testing to an isolated machine.

## 한국어

Sculith 0.2.4부터 시작할 때 `server.properties`에서 역할을 읽습니다. 서버 폴더에서 `.\sculith.exe --build-revision`으로 설치한 빌드를 확인하세요. `.\sculith.exe --list-permissions`는 플레이어 정보를 읽지 않고 내장 권한 이름과 기본값을 보여 줍니다.

1. 접속할 에디션의 온라인 인증을 켜고 Java는 암호화도 유지합니다. 플레이어가 직접 접속하면 콘솔에서 `list uuids`로 해당 로그인 UUID를 확인합니다. [저장을 연동한 계정](player-links.md)도 에디션별로 권한을 부여합니다.
2. `stop`으로 종료하고 `server.properties`를 백업합니다. 위의 `monitor` 두 줄에 실제 UUID를 넣으면 OP 없이 TPS를 확인할 수 있습니다. `builders` 두 줄은 기존 스폰 보호 검사에서 블록 편집을 허용합니다. 일반적인 설치와 파괴에 적용되며 상자, 폭발, 유체 등 모든 변경을 막는 토지 보호 기능은 아닙니다.
3. `.\sculith.exe --check`가 성공하면 다시 시작합니다. 모니터링 담당자는 게임에서 `/tps detail`, `/tps true`, `/tps false`를 차례로 확인합니다. 권한이 없는 계정에서도 같은 명령이 거부되는지 확인하세요.
4. 권한을 회수할 때는 UUID를 삭제합니다. 마지막 한 명이면 해당 역할의 설정을 모두 지우고 검사 후 재시작합니다.

여러 역할에 속하면 `deny`가 `allow`보다 우선합니다. 권한은 정확히 일치해야 하며 하위 권한으로 이어지지 않습니다. 같은 역할 안에서 중복 선언하거나 `*`를 쓰면 설정 검사가 실패합니다. 플러그인의 직접 권한 설정이 역할보다 우선하고, 명령 권한 이벤트가 결과를 바꿀 수 있습니다. 플러그인 권한을 허용하므로 오타가 있어도 문법만 맞으면 검사를 통과할 수 있습니다.

프록시나 인증이 꺼진 접속 경로가 켜져 있으면 역할 설정과 함께 시작할 수 없습니다. 로컬 `--offline` 실행에서는 허용과 거부가 모두 적용되지 않습니다.

### 허용·거부 블록

0.2.5부터는 바닐라 팩 없이도 설치할 수 있습니다. 아래 명령은 해당 좌표의 블록을 교체하므로 월드 복사본에서 먼저 확인하세요. 플레이어가 근처에 있는 상태에서 서버 콘솔에 입력합니다.

```text
setblock 10 60 8 minecraft:deny
setblock 10 70 8 minecraft:allow
```

X가 10, Z가 8인 기둥에서 일반 플레이어는 높이 61~69에 블록을 놓거나 부술 수 없습니다. 71부터는 원래 규칙이 적용됩니다. 가장 가까운 아래쪽 표식이 기준입니다. 위쪽 표식을 `setblock 10 70 8 minecraft:air`로 없애면 아래쪽 거부가 위로 이어집니다. 일반 플레이어는 표식 자체를 바꿀 수 없습니다.

Bedrock에서는 원래 허용·거부 블록으로, Java에서는 연두색·빨간색 콘크리트로 보입니다. 실제 콘크리트에는 효과가 없습니다. 표식은 명령어로 관리하며 별도 아이템은 없습니다.

`sculith:world.builder`의 기본값은 OP 4단계입니다. 이 권한은 표식에 따른 제한만 해제합니다. 스폰 보호, 게임 모드, 플러그인 취소는 유지됩니다.

양동이, 불 놓기, 표지판 수정, 도구 사용, 밀랍칠, 뼛가루 사용은 실제로 바뀌는 칸에서 권한을 검사합니다. 문과 상자는 열 수 있고 레버도 작동합니다.

모험 모드에서 블록을 부수려면 도구의 `can_break`가 대상 블록과 일치해야 합니다. 블록을 놓거나 도구·양동이를 쓸 때는 클릭한 블록을 기준으로 `can_place_on`을 확인합니다. 실제로 바뀌는 칸에도 건축 권한이 필요합니다.

- 침대는 머리와 발치 양쪽에 권한이 있어야 설치하거나 부술 수 있습니다. 아이템 드롭을 켠 서바이벌에서는 어느 쪽을 부숴도 침대 하나가 나옵니다.
- 이중 상자를 연결하거나 분리할 때, 구리 문이나 이중 구리 상자의 밀랍을 입히거나 벗길 때도 두 칸의 권한이 모두 필요합니다. 상자를 따로 두려면 웅크린 채 상자 옆의 바닥을 눌러 설치하세요.
- 문과 작은 흘림잎은 위아래 두 칸 모두에 설치 권한이 필요합니다. 설치 도중 플러그인이 위 칸을 바꾸면 아이템은 소모되지 않습니다. 물에 잠긴 상자를 부수면 물은 남습니다.
- 채굴 도중 플러그인이 건축 권한을 회수하면 블록은 그대로 남습니다. 서바이벌에서는 블록 파괴 이벤트 중 도구가 바뀌어도 채굴이 취소되며, 아이템이 떨어지거나 도구가 닳지 않습니다.
- 서바이벌과 크리에이티브에서는 손이 닿는 거리에서 밀랍을 바르지 않은 표지판을 편집할 수 있습니다. 편집을 시작할 때와 저장할 때 권한을 확인합니다. Bedrock에서 양면의 글을 보내도 편집 중인 면에만 글이 저장됩니다.
- 네더 차원문을 켜려면 틀 안쪽 모든 칸에 건축 권한이 필요합니다. 보호 규칙이나 플러그인이 점화 또는 차원문 생성을 막으면 화염구가 소모되지 않고 부싯돌과 부시도 닳지 않습니다.
- 보호 구역 옆 잔디에 뼛가루를 써도 거부된 칸에는 풀이 생기지 않습니다.

명령어, 자연 성장, 레드스톤, 폭발, 물의 흐름과 플러그인이 직접 바꾸는 블록은 별도로 관리하세요.
