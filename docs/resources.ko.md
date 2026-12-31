# 리소스팩 설정

`resource_packs/bedrock/manifest.json`이 되도록 서버 폴더에 팩을 풉니다.
새 `server.properties`의 Resource packs 구역에서 사용할 설정 앞의 `#`을 지웁니다.
기존 설정 파일에 이 구역이 없으면 아래 줄을 추가합니다. `source`에 `.mcpack` 경로를
지정해도 됩니다. 수동 Bedrock 배포 설정인 `engine.resource_pack.bedrock.enabled`는
`false`로 둡니다.

```properties
engine.resource_pack.shared.source="resource_packs/bedrock"
engine.resource_pack.shared.required=true
engine.resource_pack.shared.encrypt=true
```

`required=true`면 팩을 거부한 플레이어는 입장할 수 없습니다. `encrypt`의 기본값은
`false`입니다. 켜면 Bedrock 배포본의 파일을 AES-256-CFB8로 암호화합니다.
매니페스트와 팩 아이콘은 그대로 두며 원본 파일도 변경하지 않습니다.

서버가 처음 생성하는 `data/bedrock-pack.key`는 팩 폴더 밖에 보관하고 서버와
함께 백업하세요. 키와 원본이 그대로면 재시작 후에도 같은 배포본을 씁니다.
접속한 클라이언트에 팩을 여는 키가 전달되므로 복제를 완전히 막을 수는 없습니다.
기본 Java 앱에는 일반 ZIP을 보냅니다. Java 전송 구간도 암호화하려면 HTTPS를 쓰세요.

## Java 전용 팩 쓰기

자동 변환을 쓰려면 아래 두 설정을 생략합니다. 별도 팩은 한 가지 방식만 선택합니다.

**서버 폴더에 ZIP을 둘 때** 아래 한 줄을 추가합니다. ZIP 최상위에 `pack.mcmeta`가
있어야 합니다. Bedrock 원본 폴더 밖에 저장하세요. 구동기가 SHA-1을 계산하고 Java
포트로 파일을 그대로 보냅니다.

```properties
engine.resource_pack.shared.java_pack="resource_packs/java.zip"
```

**Java에만 배포하려면** 위의 `java_pack`만 지정하고 `source`, `mapping`,
`encrypt`는 생략합니다. Java 접속은 `java-enabled=true`로 켭니다.
이 경우 Bedrock 팩은 새로 만들지 않으며 기존 수동 배포 설정도 유지합니다.
Java 플레이어가 팩을 거절해도 입장을 허용하려면
`engine.resource_pack.shared.required=false`를 추가합니다.

**두 에디션에서 서로 다른 팩을 쓸 때**는 첫 설정의 `source`와 위의 `java_pack`을
함께 지정합니다. Bedrock 암호화는 이 경우에도 사용할 수 있습니다.

**웹에서 받을 때** 아래처럼 설정합니다. `engine.resource_pack.java.sha1`에 ZIP의
SHA-1 값 40자리를 지정하고 파일을 교체할 때 함께 갱신하세요. Java 쪽 적용 의무는
`force`로 따로 정합니다.

```properties
engine.resource_pack.java.enabled=true
engine.resource_pack.java.url="https://packs.example.org/java.zip"
engine.resource_pack.java.force=true
```

설정을 바꾸면 서버를 재시작합니다. 로컬 파일만 바꿨다면 콘솔에서
`reload resourcepack`을 실행합니다. 검증에 성공하면 다음 접속부터 새 팩을
받습니다. 파일이 잘못되면 기존 팩을 계속 씁니다.

## Bedrock 원거리 지형

[원경 팩 설치 방법](../examples/distant-terrain/README.ko.md)에 따라 여섯 지형 모델을 한 번에 등록합니다. 공유 팩을 이미 운영 중이라면 기존 매니페스트와 다른 모델을 유지하고 원경 파일과 매핑만 병합하세요.

일반 청크의 전송 범위에는 원경 타일을 겹쳐 그리지 않습니다. 청크 경계를 오갈 때는 양쪽 시야에 계속 남는 타일을 우선해서 깜빡임을 줄입니다. 거리가 비슷한 타일은 크기별로 방향을 나누어 고릅니다. 조사하지 않은 지형은 비어 보일 수 있습니다. 해안선의 물과 땅은 서로 다른 타일로 표시하며 밤에는 원경도 어두워집니다.

월드마다 원경을 조사하는 구역을 최대 32곳으로 제한합니다. 플레이어가 멀리 흩어지면 가까운 24곳을 우선하고 나머지 8곳은 차례로 조사합니다. 서버가 바쁘거나 저장 파일을 읽는 중이면 교대가 늦어질 수 있습니다. 다음 차례를 기다리는 동안 이미 보낸 타일은 현재 원경 범위 안에서만 유지합니다. 일반 청크와 겹치거나 월드를 옮기면 해당 타일을 지웁니다.

## 자동 변환 범위

| 대상 | 기본 Java 앱 | Sculith Companion 설치 시 |
| --- | --- | --- |
| 블록·아이템 PNG | 이름과 경로를 맞춰 변환 | 동일 |
| 세로형 텍스처 애니메이션 | 프레임 순서·간격·보간 적용 | 동일 |
| 플레이어 애니메이션 | 기본 동작 유지 | 머리·몸·양팔·양다리의 이동, 회전, 크기 키프레임 재생 |
| 임의 Molang, 중첩 상태 제어, 커스텀 뼈대 | Bedrock에서만 사용 | Bedrock에서만 사용 |

플레이어 정의는 `entity/player.entity.json`에서 먼저 찾습니다. 이 파일에
`minecraft:player`가 없으면 `entity/` 아래에서 식별자가 일치하는 파일을 찾습니다.
여러 파일이 일치하면 해당 동작의 변환을 건너뛰고 충돌을 기록합니다.
베드락 JSON에는 `//`와 `/* … */` 주석을 쓸 수 있습니다. `mapping.json`과
자바 팩의 메타데이터에는 주석을 넣지 마세요.

플레이어 동작은 `scripts.animate`와 컨트롤러에 적힌 순서대로 적용합니다.
같은 동작을 여러 조건에 연결해도 각각 유지합니다. 한 상태만 쓰거나, 서로 반대인
조건 한 쌍으로 두 상태를 오가는 컨트롤러를 지원합니다.
`q.is_on_ground == 0`은 공중에 있을 때만 적용합니다.
Companion 0.2.2부터 `q.is_moving && !q.is_sprinting`처럼 여러 조건을 동시에
검사합니다. 이 동작은 달리지 않고 이동할 때 재생됩니다. 이동, 질주, 웅크리기,
수영, 활공, 수면, 아이템 사용, 탑승, 지면 접촉을 검사할 수 있습니다. 식 하나에
조건을 최대 10개까지 쓸 수 있습니다. 이전 Companion은 새 조건이
필요한 동작만 건너뜁니다.

Sculith 0.2.3부터 괄호를 8단계까지 중첩할 수 있습니다.
`q.is_moving && !(q.is_sprinting || q.is_swimming)`은 이동 중에 질주와 수영을
제외합니다. Alpha 8에서는 `q.is_moving && !q.is_sprinting && !q.is_swimming`으로
씁니다. 하나 이상 참이면 되는 `A || B`나 `!(A && B)`, 알 수 없는 쿼리,
서로 모순되는 조건이 섞이면 해당 동작 전체를 건너뜁니다.

`"1.25"`처럼 따옴표를 쓴 숫자도 읽습니다.
회전·이동·크기에 숫자 하나나 원소 하나짜리 배열을 쓰면 세 축에 같은 값을 적용합니다.
한 시점에 서로 다른 `pre`와 `post`가 있으면 직전까지는 `pre`로 보간하고
그 시점부터 `post`로 바꿉니다. 이 경우 키프레임을 최대 2개 사용합니다.
기본 보간은 선형입니다. `"lerp_mode": "catmullrom"`으로 지정한 키프레임의
곡선을 유지하려면 Companion 0.2.1 이상을 사용하세요. 이전 버전은 같은
키프레임을 직선으로 잇습니다. 곡선은 키프레임 한도에 추가로 계산되지 않습니다.
팩 전체 한도는 동작 64개와 키프레임 4,096개이며 동작당 최대 600초입니다.
스크립트가 없으면 `animation.player.walk` 등 알려진 이름을 사용합니다.
Java ZIP 안의 `sculith-conversion.json`에서 변환 결과와 제외 이유를 확인할 수
있습니다. Java 전용 ZIP을 지정하면 그 파일을 그대로 보내므로 자동으로 합치지 않습니다.

Java 26.4와 26.4.1은 같은 `sculith-companion-26.4.jar`를 사용합니다.
Java 26.3은 `sculith-companion-26.3.jar`를 사용합니다.
[서버와 같은 릴리스](https://github.com/SKYRPG8957/Sculith/releases)에서 게임 버전을
지원하는지 확인하고 **Assets**에서 해당 JAR과 `.sha256`을 받으세요.
체크섬을 확인하고 Fabric Loader 0.20.1 이상과 같은 게임 버전용 Fabric API를 설치한 뒤
해당 JAR 하나를 Java 클라이언트의 `mods/`에 넣습니다. 서버에서 보내는 팩을 수락하세요.

[세부 매핑과 프록시 설정](resources.md) · [Companion 설치 및 빌드](../companion/README.md)

## 입자 명령

양쪽에서 같은 효과를 쓰려면 Java 입자 이름과 필요한 속성을 함께 지정하세요.
다음 명령은 실행 위치 한 칸 위에 하트, 붉은 가루, 참나무 원목 조각을 표시합니다.

```mcfunction
particle minecraft:heart ~ ~1 ~
particle minecraft:dust{color:[1.0,0.0,0.0],scale:1.0} ~ ~1 ~ 0.1 0.1 0.1 0 12
particle minecraft:block{block_state:{id:"minecraft:oak_log",properties:{axis:"x"}}} ~ ~1 ~
```

Bedrock 채팅과 콘솔, 명령 블록에서는 [기본 효과 이름 194개](../crates/sculith-command/src/argument_types/particle/bedrock.rs)도 쓸 수 있습니다.
`particle minecraft:basic_flame_particle ~ ~1 ~`는 Bedrock에 원래 효과를 보내고 Java에는 불꽃을 보냅니다.
Java 앱에서 직접 입력할 때는 앱이 인식하는 이름인 `minecraft:flame`을 쓰세요.

두 에디션에서 이름이 겹치면 속성 유무에 따라 동작이 달라집니다.
`falling_dust`, `geyser_base`, `geyser_plume`, `geyser_poof`에 필요한 속성을
생략하면 Bedrock에만 효과를 보냅니다. 동결 효과는 Bedrock 1.26.63과 Java 26.3에서 눈송이로 표시됩니다.

Bedrock은 수량이 0이면 지정한 위치에서 한 번, 양수면 한 호출에 최대 64번 효과를 보냅니다.
지원하는 입자와 색상, 크기, 속도는 에디션마다 다릅니다.
