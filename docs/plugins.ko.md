# 플러그인 빌드와 설치

두 에디션에서 같이 쓰는 명령어나 폼은 Rust로 작성해 Wasm 컴포넌트 하나로 배포할 수 있습니다. 플레이어는 모드 없이 접속합니다. 서버 내부 이벤트와 자료형을 직접 다루는 네이티브 Rust 플러그인은 서버와 같은 소스와 도구로 빌드하세요.

## 첫 명령어 실행

[sculith-rpg](../examples/sculith-rpg/src/lib.rs)는 최고 경험치와 사용한 회복 횟수를 플레이어별로 저장합니다. 운영 월드에 적용하기 전에 새 테스트 월드에서 확인하세요. 기본 구동기로 실행할 수 있습니다.

1. 서버 콘솔에서 `stop`을 입력합니다. 프로세스가 끝나면 월드와 설정, 기존 플러그인을 백업합니다.
2. 서버와 같은 버전의 소스 루트에서 다음 명령을 실행합니다.

```sh
rustup target add wasm32-wasip2
cargo build --locked --release --target wasm32-wasip2 --manifest-path examples/sculith-rpg/Cargo.toml
```

3. `examples/sculith-rpg/target/wasm32-wasip2/release/sculith_rpg.wasm`을 서버 폴더의 `plugins/sculith-rpg.wasm`으로 복사합니다. `CARGO_TARGET_DIR`을 지정했다면 그 경로 아래의 `wasm32-wasip2/release`에 있습니다.
4. 서버를 시작합니다. 권한 확인이 나오면 플러그인 이름과 요청 항목을 확인합니다. 게임 안에서 `/rpg`를 입력합니다. 상태와 회복 횟수가 표시됩니다. `/rpg heal`은 남은 횟수와 체력에 따라 처리됩니다.

### 코드를 바꿀 때

| 바꿀 동작 | [src/lib.rs](../examples/sculith-rpg/src/lib.rs)에서 찾을 위치 |
| --- | --- |
| 명령어 등록과 하위 명령어 | `on_load`에서 `Command::new`와 `CommandNode::literal` |
| 권한 | `sculith-rpg:play`와 `PermissionDefault::Allow`. 기본값은 모든 플레이어가 사용 가능 |
| 경험치 처리 | `EarnExperience`와 `PlayerExpChangeEvent` |
| 플레이어 데이터 | `get_int`, `set_int`에 쓰는 네임스페이스와 키. 변경하면 기존 값을 읽지 못할 수 있습니다. |

새 명령어가 필요하면 `examples` 안에서 프로젝트를 복사한 뒤 패키지명, 명령어, 권한, 데이터 네임스페이스를 함께 변경하세요. 패키지명을 바꾸면 복사한 프로젝트의 `Cargo.lock`도 갱신해야 합니다. 새 경로로 위 빌드 명령을 한 번만 `--locked` 없이 실행하고 변경된 잠금 파일을 확인하세요.

[시작 폼](../examples/bedrock-intro/plugin/src/lib.rs)은 접속 처리와 `/sculithintro`를, [길드 예제](../examples/bedrock-guild/README.ko.md)는 두 에디션의 리소스팩 연결을 보여 줍니다.

소개 폼의 글꼴과 이미지는 플러그인에 들어 있지 않습니다. 예제를 내 서버에 맞게 바꿀 때는 [공통 리소스팩](resources.ko.md)에 필요한 텍스처와 글꼴을 넣고 [글꼴 매핑](resources.md#explicit-mappings)의 `bitmap_fonts` 설정과 플러그인의 글꼴 이름을 맞추세요.

## 실행 중 플러그인 관리

서버 콘솔에서는 맨 앞의 `/`를 생략합니다. 게임 안에서는 `sculith:command.plugin` 권한이 필요합니다. 기본값은 OP 3단계 이상입니다.

| 명령 | 동작 |
| --- | --- |
| `/plugin list` | 활성 플러그인의 등록 이름과 버전을 표시합니다. |
| `/plugin load sculith-rpg.wasm` | `plugins/` 바로 아래의 파일을 불러옵니다. 확장자를 뺀 파일명이 겹치면 확장자까지 입력하세요. 이미 활성화된 등록 이름은 다른 파일로도 다시 로드할 수 없습니다. |
| `/plugin unload sculith-rpg` | 목록에 나온 등록 이름으로 실행을 중지합니다. 파일은 남으므로 다음 시작 때 다시 로드됩니다. |
| `/plugin hotreload enable` | 개발 중에 Wasm 파일을 추가하거나 변경하면 자동으로 불러옵니다. |
| `/plugin hotreload disable` | 자동 로드를 끕니다. 실행 중인 플러그인과 명령어 자동완성은 유지합니다. |

필수 플러그인은 등록 이름으로 찾습니다. 파일이 없거나 시작에 실패하면 그 플러그인을 필요로 하는 모듈만 건너뜁니다. 두 플러그인이 서로를 필요로 하는 경우에도 해당 모듈은 시작하지 않습니다. 사용 중인 플러그인을 내리려면 의존하는 모듈부터 중지하세요.

종료 중 `on_unload failed`가 나오면 플러그인은 이미 중지됐지만 데이터 저장이 끝나지 않았을 수 있습니다. 로그와 플러그인 데이터 파일을 확인한 후 다시 불러오세요.

파일명이나 등록 이름에 공백이 있으면 큰따옴표로 감싸세요. `/plugin load "Town Tools.wasm"`으로 불러온 플러그인이 목록에 `Town`으로 표시되면 `/plugin unload Town`으로 내립니다. 두 에디션 모두 명령 권한이 있는 플레이어에게만 파일명과 등록 이름이 자동완성에 표시됩니다. 파일 변경이 아직 표시되지 않으면 전체 파일명을 직접 입력할 수 있습니다.

다음 시작 때도 플러그인을 끄려면 서버를 종료하고 해당 파일을 `plugins/` 밖으로 옮기거나, `server.properties`에서 등록 이름으로 `engine.plugins.overrides.sculith-rpg.enabled=false`처럼 설정합니다.

자동 로드를 켠 상태에서 Wasm 파일을 교체하기 전에 이전 파일을 `plugins/` 밖에 백업하세요. 새 파일의 사전 검사에 실패하면 기존 버전은 계속 실행됩니다. 기존 버전이 내려간 뒤 새 버전의 초기화가 실패하면 자동 로드를 끄고 백업을 복원하세요. `/plugin list`에 이름이 없으면 `/plugin load`로 다시 불러옵니다.

## 플러그인이 오류로 멈출 때

Wasm 플러그인에서 오류가 나거나 제한 시간을 넘기면 그 플러그인만 중지합니다. 서버와 다른 플러그인은 계속 실행됩니다. 서버는 중지한 플러그인을 다시 불러온 뒤 결과를 콘솔과 접속 중인 운영자에게 알립니다.

10분 안에 세 번 다시 불러와도 또 멈추면 그대로 꺼 둡니다. 콘솔의 오류 내용을 확인하고 원인을 고친 뒤 `/plugin load`로 불러오세요. 멈춘 플러그인은 `on_unload`를 실행하지 못하고 메모리에 있던 값도 잃습니다. 중요한 데이터는 바뀔 때마다 저장하세요.

| 설정 | 기본값 | 동작 |
| --- | --- | --- |
| `engine.plugins.max_call_seconds` | `10` | 이벤트, 명령어, 예약 작업, 메시지를 한 번 처리하는 데 쓸 수 있는 시간(초)입니다. 네트워크 응답을 기다리는 시간도 포함합니다. 서버가 대신 처리하는 시간은 빼고 셉니다. `0`이면 제한하지 않습니다. |
| `engine.plugins.max_load_seconds` | `60` | 플러그인을 시작하거나 끝내는 데 쓸 수 있는 시간(초)입니다. `0`이면 제한하지 않습니다. |
| `engine.plugins.restart_after_error` | `true` | `false`로 바꾸면 오류로 멈춘 플러그인을 다시 불러오지 않습니다. |

`engine.plugins.overrides.<플러그인 이름>` 아래에 같은 설정을 쓰면 그 플러그인에만 적용됩니다. 외부 서버의 응답을 오래 기다리는 플러그인은 `engine.plugins.overrides.sculith-rpg.max_call_seconds=30`처럼 늘리세요.

반복 작업은 앞에서 시작한 실행이 끝나지 않았으면 그 차례를 건너뜁니다. 지형을 만드는 플러그인이 멈추면 만들다 만 청크는 저장하지 않고, 다시 불러온 플러그인이 처음부터 만듭니다.

네이티브 플러그인은 서버와 같은 프로세스에서 실행되므로 이 제한이 적용되지 않습니다.

## 네이티브 플러그인 업데이트

개발 버전의 Rust 네이티브 ABI는 99입니다. 생성기 광산 수레가 각 몹의 생성 조건을 함께 보관합니다. ABI 98부터 청크의 바이옴 섹션에 블록별 편집 내역이 추가됐습니다. `BiomeSection::block`은 블록 하나의 바이옴을, `quarts`는 4×4×4칸 단위의 팔레트를 반환합니다.
Sculith 0.2.9(ABI 96)나 ABI 97·98 개발 빌드에서 업그레이드할 때는 서버와 네이티브 플러그인을 함께 다시 빌드하세요. Wasm 플러그인은 그대로 사용할 수 있습니다.
직접 만든 몹이 피해를 입는 즉시 16블록보다 먼 곳에 영향을 준다면 `Mob::reaction_reach`에서 그 거리를 반환하세요.
같은 커밋과 Rust 버전을 사용해도 Cargo가 서로 다른 의존성 기능을 선택할 수 있습니다.
서버와 네이티브 플러그인을 같은 워크스페이스에서 한 번에 빌드하세요.

```sh
cargo build --release --locked -p sculith -p my-plugin
```

`my-plugin`을 플러그인의 Cargo 패키지 이름으로 바꾸세요. 여러 플러그인을 함께 쓴다면
같은 명령에 `-p`로 추가합니다. 서버를 종료하고 실행 파일과 플러그인을 함께 교체하세요.
`Native plugin build mismatch`가 표시되면 해당 플러그인이 로드되지 않습니다.
서버와 플러그인이 같은 빌드의 산출물인지 확인하세요.

이 검사는 호환되지 않는 빌드를 걸러냅니다. 네이티브 코드는 서버 권한으로 실행되므로
신뢰하는 라이브러리만 설치하세요. Wasm 0.1과 0.2 플러그인은 이 변경으로 재빌드할 필요가 없습니다.

Rust 플러그인에서 조합법을 추가할 때는 `Context::register_recipe`를 쓰세요.
플러그인이 정상적으로 로드된 뒤부터 사용할 수 있고 `/reload`를 실행해도 유지됩니다.
플러그인을 끄면 해당 플러그인이 등록한 조합법만 사라집니다. 다른 플러그인과
같은 네임스페이스를 사용해도 소유자는 플러그인별로 구분합니다.
Wasm 0.1과 0.2에서는 기존 등록 함수를 그대로 사용하세요.

등록한 조합법을 숨기려면 `/recipe take <플레이어> <조합법 ID>`를, 다시
보이려면 `/recipe give <플레이어> <조합법 ID>`를 사용하세요. 이 설정은
접속 중에만 유지됩니다. 책에서 숨겨도 재료를 직접 놓으면 제작할 수 있습니다.
Bedrock에서 `*`를 쓰면 조합대 목록만 바뀝니다. 플러그인을 켜거나 끌 때
운영자의 조합법 자동완성도 함께 갱신됩니다.

블록 교체 시 월드에는 이미 새 블록이 있습니다. 이전 상태가 필요한 블록 엔티티는 `BlockEntity::on_block_replaced_with_state`에서 인자로 받은 상태 ID를 사용하세요. 기본 구현은 기존 `on_block_replaced`를 한 번 호출합니다. 새 메서드를 재정의하면 기존 인벤토리 드롭 처리를 유지할지도 함께 결정해야 합니다.

전체 바닐라 팩에서 `World::spawn_entity`로 새로 만든 몬스터를 등록하면 자연 생성 자리가 줄어들지 않습니다. 두 Wasm API의 `spawn-entity`도 같습니다. Rust에서 자연 생성으로 집계하려면 `World::spawn_creature`에 `CreatureSpawnReason::Natural`을 지정하세요. 저장된 몬스터는 생성 출처를 복원합니다. 출처가 없는 이전 월드의 몬스터는 계속 집계합니다.

탐험 지도 지원으로 지도 저장 구조와 전리품 처리 방식이 바뀌었습니다. `MobEntity`에 자연 생성 한도에서 제외할 몬스터를 구분하는 필드가 추가됐습니다. `MerchantScreenHandler::on_trade` 콜백은 거래 목록의 인덱스와 `&mut TradeRewards`를 받습니다. 플레이어나 인벤토리에 접근하는 보상은 `TradeRewards::defer`로 등록하세요. 구매한 아이템을 지급하고 거래 창 잠금을 해제한 뒤 실행됩니다.

ABI 78에서 엔티티가 물약 효과의 남은 시간과 포털 이동에 필요한 월드 상태를 보관하는 방식이 바뀌었습니다. ABI 77에서 월드, 엔티티, 블록 엔티티의 구조가 바뀌었습니다. `LivingEntity::fall_distance`를 직접 다루는 코드는 블록 단위의 `f64` 값을 읽고 씁니다. ABI 76에서는 조합 결과, 지도 저장, 지도 제작대와 프로토콜 버전에 쓰는 자료형이 바뀌었습니다.

신호기 결제 칸을 클릭하면 `InventoryClickEvent`가 발생합니다. 결제 칸에서 재료를 꺼낼 때 조합 이벤트는 발생하지 않습니다. 클릭 콜백에서 창을 닫고 같은 신호기를 다시 열어도 원래 클릭으로 새 결제 칸을 바꿀 수 없습니다.

자연 스폰을 거를 때 `CreatureSpawnEvent`의 `spawn_reason`은 `"natural"`이고 `player`는 `None`입니다. `CreatureSpawnReason`을 모두 나열한 `match`에는 `Natural`을 추가하세요. 생물군계와 구조물의 자연 스폰은 `CreatureSpawnEvent`를 먼저 보냅니다. 여기서 취소하면 `EntitySpawnEvent`를 보내지 않습니다. 어느 쪽에서든 취소하면 몹을 월드에 등록하지 않고 개체 수 제한에도 포함하지 않습니다.

Rust 플러그인에서 조합 결과를 만들 때 기존 구조체 리터럴을 `OwnedRecipeResult::new(item_id, count)`로 바꾸세요. 이름이나 아이템 구성 요소까지 유지하려면 아이템 스택을 먼저 설정하고 `OwnedRecipeResult::from(&stack)`으로 등록하세요. 등록 뒤 원본을 바꿔도 이미 등록한 결과는 유지됩니다.

Bedrock 1.26.70과 1.26.71은 프로토콜 2259를 공유하므로 Rust에서는 둘 다 `V_1_26_70`으로 식별됩니다. 네트워크 패킷 번호를 선택할 때는 아래의 프로토콜 번호를 사용하세요.

이전 Windows 실행 파일은 업데이트할 때 이 안내를 표시하지 않을 수 있습니다. 서버의 [`PLUGIN_API_VERSION`](../crates/sculith-core/src/plugin/mod.rs)과 플러그인의 `SCULITH_API_VERSION`이 다르면 로더가 실행을 거부합니다. 숫자만 바꾸면 메모리 레이아웃이 달라 서버가 종료될 수 있습니다.

ABI 69부터 `BonemealArgs`에 행동 주체인 `player`가 들어갑니다. 디스펜서나 자연 성장에는 플레이어가 없습니다. 직접 `BlockBehaviour`를 구현했다면 `perform_bonemeal`에서 뼛가루를 소비할 때만 `true`를 반환하세요. 보호된 칸이나 취소된 작업은 `false`입니다. 이 변경은 Wasm 플러그인에 영향을 주지 않습니다.

### 패킷과 효과음

Wasm의 Java `send_packet`은 받는 플레이어의 버전으로 패킷 번호와 내용을 인코딩합니다. 원시 바이트를 직접 보내는 `send_raw_packet`은 플러그인에서 접속 버전에 맞게 구성해야 합니다.

`PacketSentEvent`의 ID와 본문은 수신자에게 전송할 형식입니다. Java 26.3에서 소리 재생과 중지 ID는 119와 121입니다. 26.4와 26.4.1에서는 120과 122입니다. 이벤트를 변경할 때는 에디션과 버전을 모두 확인하세요.

패킷 이벤트는 필요한 종류만 받도록 등록하세요. 플레이어마다 1초에 수백 개의 패킷이 오가므로, 모두 받으면 플러그인이 하는 일이 없어도 서버가 느려집니다.

```rust
context.register_packet_event_handler::<PacketSentEvent, _>(
    ChatFilter,
    EventPriority::Normal,
    true,
    &PacketTypes {
        java: vec!["system_chat".to_string()],
        bedrock: vec!["Text".to_string()],
    },
)?;
```

Java는 바닐라 패킷 이름을, Bedrock은 프로토콜의 패킷 이름을 씁니다. Java 이름은 [packets.json](../assets/packets.json), Bedrock 이름은 [bedrock/packets.json](../assets/bedrock/packets.json)에서 찾을 수 있습니다. 이름을 적지 않은 에디션의 패킷은 받지 않습니다. 목록에 없는 이름이 있으면 등록에 실패합니다. 네이티브 플러그인은 `Context::register_packet_event`를 쓰세요. 이 함수를 쓰는 Wasm 플러그인은 서버를 먼저 업데이트한 뒤 배포하세요. Wasm 0.2에는 아직 이 함수가 없습니다.

서버는 패킷을 보내는 코드가 끝난 뒤 `PacketSentEvent`를 처리합니다. 처리하는 동안 같은 플레이어에게 갈 다음 패킷은 기다리므로 도착 순서는 바뀌지 않습니다. 이벤트 안에서 같은 플레이어에게 보낸 패킷은 원래 패킷보다 먼저 나갑니다. 플러그인이 패킷을 제때 처리하지 못하면 다른 플레이어의 움직임이 뜸하게 보이고, 서버는 그 플러그인의 이름을 로그에 남깁니다. 순서와 예외는 [Packet events](packets.md#when-sent-packet-callbacks-run)에 정리돼 있습니다.

Sculith 0.2.7에서 Wasm 0.1과 0.2 모두 `as_java()` 또는 `as_bedrock()`으로 얻은 플레이어의 `get_protocol_version()`을 쓸 수 있습니다. WIT에서는 `get-protocol-version`입니다. 기존 `get_version()` 열거형이 최신 버전을 `Unknown`으로 반환할 수 있어도 이 메서드는 접속에 사용한 번호를 반환합니다. 새 메서드를 가져오는 플러그인은 서버를 먼저 업데이트한 뒤 배포하세요.

| 클라이언트 | 프로토콜 |
| --- | --- |
| Java 26.3 / 26.4 / 26.4.1 | 777 / 778 / 779 |
| Bedrock 1.26.63 / 1.26.70·71 | 2225 / 2259 |

효과음 이름은 `entity.experience_orb.pickup`처럼 단어 안의 밑줄을 그대로 씁니다. 공통 리소스팩의 소리 매핑이 [기본 매핑](../crates/sculith-core/src/resource_pack/sounds.rs)보다 우선합니다. Bedrock에 대응하는 기본음이 없으면 팩에 직접 연결하세요. Bedrock은 소리 중지 패킷에서 카테고리를 구분하지 못하므로 특정 소리를 멈추려면 이름을 지정하세요.

### 명령 등록과 해제

서버 기본 명령과 다른 플러그인이 등록한 명령은 덮어쓸 수 없습니다. 별칭만 겹치면 해당 별칭을 건너뜁니다. `Context::unregister_command`에는 이 플러그인이 등록한 명령 이름이나 별칭을 전달하세요. 해제하면 하위 명령과 별칭도 함께 없어집니다. 명령 목록이 바뀐 뒤에는 이름이나 전역 ID로 노드를 다시 찾으세요. 기존 트리의 로컬 ID는 새 트리에서 다른 노드를 가리킬 수 있습니다.

`Context::player_has_permission`은 실행 중에 부여하거나 거부한 권한, 로그인 UUID에 연결한 역할, 등록된 기본값을 순서대로 확인합니다. 권한 검사 이벤트에서 호출해도 같은 이벤트가 반복되지 않습니다.

## Wasm 서명과 권한

`server.properties`에서 서명 검증과 로드 허용 여부를 따로 설정합니다.

| 설정 | 기본값 | 동작 |
| --- | --- | --- |
| `engine.plugins.verify_signatures` | `true` | 파일을 열 때 서명을 확인하고 서명이 없거나 유효하지 않으면 경고합니다. |
| `engine.plugins.allow_unsigned` | `true` | `false`로 바꾸면 유효한 서명이 있는 Wasm 파일만 로드합니다. |
| `engine.plugins.overrides.<플러그인 이름>.allow_unsigned` | 서버 설정 상속 | 해당 플러그인에만 적용됩니다. 파일명 대신 플러그인에 등록된 이름을 씁니다. |

`verify_signatures=false`여도 `allow_unsigned=false`가 적용되는 플러그인은 서명을 확인합니다. 예외를 허용하기 전에 파일의 출처를 확인하세요. 이름이 같은 다른 파일에도 예외가 적용됩니다.

서버가 실행 중일 때 Wasm 파일을 바꿔도 이미 열어 둔 파일의 서명 판정이 바뀌지 않습니다. 권한 승인 기록은 파일 내용과 요청 권한을 기준으로 찾습니다. 새 파일을 불러온 뒤에는 콘솔의 `plugin list`에서 이름과 버전을 확인하세요.

승인과 거부 기록은 `plugins/permission_cache.json`에 저장됩니다. 동시에 여러 파일을 불러와도 각 파일의 결정이 남습니다. 같은 파일과 같은 권한에 대해 두 요청의 답이 다르면 거부를 우선합니다. 기록이 손상됐거나 16 MiB를 넘거나 새 결정을 저장할 수 없으면 이 기록이 필요한 플러그인의 로드를 중지합니다. 서버를 끈 뒤 정상 백업에서 파일을 복구하세요. 기록을 삭제하면 이전에 거부한 결정도 사라집니다.

## 로딩 문제가 있을 때

- 파일을 교체하는 동안 같은 경로나 등록 이름으로 다시 불러오면 거부됩니다. 기존 플러그인의 종료 처리가 끝난 뒤 `plugin list`로 상태를 확인하세요.

- `--list-permissions`는 서버 내장 권한만 출력합니다. 플러그인 권한은 플러그인이 로드될 때 등록됩니다. [역할 설정](roles.md#한국어)을 확인하세요.
- 격리된 테스트 서버에서 직접 빌드한 예제가 거부되면 `engine.plugins.overrides.sculith-rpg.allow_unsigned=true`로 해당 플러그인만 허용하세요. `--check`는 Wasm 파일을 열지 않으므로 시작 로그도 확인하세요.
- 시작할 때 `Duplicate plugin`이 기록되면 로그에 나온 두 경로를 확인하세요. 등록 이름이 같으면 서버가 경로순으로 첫 번째 파일을 선택하고 나머지는 건너뜁니다. 서버를 중지하고 사용할 파일 하나만 남긴 뒤 다시 시작하세요.
- `sculith-plugin-api`의 `register_plugin!`은 Wasm 진입점을 내보냅니다. 네이티브 플러그인은 [로더](../crates/sculith-core/src/plugin/loader/native.rs)가 확인하는 `SCULITH_API_VERSION`, `sculith_bind_host`, `METADATA`, `plugin`을 내보냅니다. 네이티브 코드는 서버 프로세스의 권한으로 실행되므로 출처를 확인하세요. [연결 테스트 코드](../tests/interop/connections/src/lib.rs)는 인벤토리와 이벤트를 의도적으로 변경하므로 격리된 테스트에서만 씁니다.
- 네이티브 플러그인 파일을 교체할 때는 먼저 서버를 종료하세요. `plugin unload`를 실행해도 라이브러리가 메모리에 남을 수 있습니다. 이 경우 `plugin load`로 다시 불러와도 이전 코드가 실행되고, 파일을 덮어쓰면 서버가 비정상 종료될 수 있습니다.

문제가 생기면 서버를 종료하고 새로 넣은 파일을 치운 뒤 이전 플러그인과 백업을 복구합니다. 삭제한 플러그인이 이미 저장한 데이터는 월드에 남을 수 있습니다. [월드 백업 및 복원](world-snapshot.md)을 참고하세요.
