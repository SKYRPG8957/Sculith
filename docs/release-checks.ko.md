# 정식판 후보 검수

같은 커밋에서 Linux 서버와 Windows 패키지를 빌드한다. 각 실행 파일의
`--build-revision` 결과와 SHA-256을 기록한다. 서버나 플러그인을 바꾸면
새 회차로 분리한다. 운영 월드는 중지한 상태에서 복사해 사용한다.

개발 버전의 네이티브 Rust 플러그인 ABI는 99다. 생성기 광산 수레의 내부 구조가 바뀌었으므로 ABI 98 개발 빌드의 플러그인도 서버와 함께 다시 빌드한다.
이전 릴리스의 네이티브 플러그인이 초기화 전에 거부되는지 확인한다.
네이티브 플러그인은 서버와 한 번에 빌드한다. ABI 번호가 같아도 별도 빌드에서
Tokio 의존성이 달라지면 런타임을 공유할 수 없다.

```sh
cargo build --release --locked -p sculith -p sculith-interop-connections
python3 tests/interop/native_build.py target/release/sculith target/release/libsculith_interop_connections.so
```

Linux에서 `NATIVE_BUILD_PASS`는 같은 빌드의 플러그인 하나를 로드하고
이전 ABI, 빌드 ID 누락, 빌드 ID 불일치 세 건을 구별해 거부한 뒤 정상 저장·종료했음을 뜻한다.
이후 `player_reconnect.py`로 퇴장 처리 중 동일 UUID의 접속 거부와 다른 플레이어의 접속을 확인한다.

Linux GNU 빌드에서는 `allocator` 테스트로 서버와 네이티브 플러그인이 공유할
할당 함수를 확인한다. Windows와 musl 빌드의 할당기는 기존 설정을 유지한다.
`entity_islands`와 `tick_graph` 테스트로 같은 위치에 영향을 주는 엔티티가
목록 순서대로 실행되는지, 서로 독립적인 엔티티가 병렬로 실행되는지 확인한다.
`entity_index` 테스트에서는 한 구역에 몰린 몹과 넓게 흩어진 몹을 각각 조회해
엔티티 종류별 검색 결과와 순서를 전체 검색 결과와 대조한다.

Wasm은 0.1과 0.2 구성 요소로 각각 호환성을 확인한다.

* 공통 리소스팩은 Java 779·778·777과 Bedrock 2259·2225를 조합한 여섯 접속에서 확인한다.
  `shared_resources.py`에 `--java-protocol`과 `--bedrock-protocol`을 지정한다.
  Wasm이 받은 양쪽 프로토콜 번호와 실제 전송된 소리의 변경·취소, 폼 응답을 대조한다.
  Java 779와 777에서는 각 Bedrock 버전과 함께 입자와 모델의 재접속·재시작도 검사한다.
  `--particles`는 양쪽 접속자가 준비된 뒤 명령을 실행한다. 수신자 제한, 동결 효과의 구버전 대체,
  용의 숨결 수량, 네이티브 불꽃과 `eyeblossom_open` 효과의 변환, 필수 속성이 누락된 입자의 처리까지 확인한다.
  `falling_dust`와 `geyser_base`에 속성을 생략하면 Bedrock만 수신해야 한다.
  마지막 거품 기둥을 양쪽에서 받아야 누락과 중복을 판정할 수 있다.
  이 검사는 패킷과 서버 상태만 다룬다. 앱의 화면과 소리는 실기에서 따로 확인한다.

## 접속과 아이템 보존

* 온라인 모드에서 Bedrock 직접 접속과 LAN 접속을 각각 확인한다. 같은 계정으로 재접속하면 같은 인벤토리가 열려야 한다.
* Bedrock에서 작업대, 석재 절단기, 숫돌을 열고 보관함과 커서로 결과물을 나눠 옮긴다. 거부된 요청은 재료, 커서, 경험치, 바닥 아이템을 바꾸지 않아야 한다. 월드 저장과 재시작 뒤에도 수량을 다시 센다.
* Java에서 다른 손의 책을 서명하고 보조 슬롯의 초안을 편집한다. 선택한 슬롯과 책의 추가 속성이 유지되는지 확인한다.
* 상자와 명령 블록이 든 청크를 Java로 처음 받을 때, 블록을 바꿀 때, 저장한 월드를 다시 열 때를 비교한다. 상자 내용과 명령은 허용된 메뉴에서만 표시되고 표지판 글자는 계속 보여야 한다.
* 폭발 후에는 살아남은 블록과 모든 드롭의 수량을 더한다. 드롭이 합쳐지므로 엔티티 개수만 세면 안 된다. 플러그인에서 드롭을 취소한 경우도 확인한다.
* 베드락과 자바로 각각 걷기, 계단 오르기, 탑승, 활강, 포털 이동과 서버 순간이동을 확인한다. 정상 이동이 반복해서 되돌아가면 이동 검증을 통과한 것으로 기록하지 않는다.

프로토콜 클라이언트의 수신 기록과 공식 게임 화면에서 확인한 결과를 분리한다. 폼 조작, 렌더링, 프레임과 실제 계정의 권한 유지는 공식 앱에서 다시 확인한다.

### 전체 팩의 동작 검사

* 새 생존 월드에서 경험치 40레벨, 책 7권, 청금석 8개로 마법 부여대를 연다. 첫 번째 제안을 수락하고 창을 닫으면 책 6권, 저장된 마법이 있는 책 1권, 청금석 7개와 39레벨이 남아야 한다. 플러그인에서 부여를 취소하면 비용과 결과가 달라지지 않아야 한다.
* 폭발 드롭 감소를 끄고 흙 위에 횃불 25개를 설치한 뒤 TNT를 터뜨린다. 부서지지 않은 횃불과 바닥의 횃불 수량을 합해 25개인지 확인한다. 레일도 같은 조건으로 반복한다.
* 스켈레톤 장비는 새 평지 월드에서 자연 스폰으로 확인한다. 밤으로 고정하고 기존 몹을 비운 다음 360틱 뒤에 활의 마법을 센다. 보통 난이도와 월드 시간 18,000틱에서 두 번, 어려움과 1,938,000틱에서 다섯 번 반복한다. 활의 전체 수, 마법이 있는 활의 수, 활 한 개에 붙은 마법의 개수를 구분한다. 두 조건은 난이도와 월드 시간이 함께 다르므로 한 변수의 영향으로 단정하지 않는다.
* 장비에 마법이 붙을 확률과 종류를 고르는 비용은 별개다. 지역 난이도 배율이 0·0.5·1일 때 비용 범위는 각각 5·5~13·5~22다. 정해진 난수열을 쓰는 단위 검사에서 범위와 추가 마법 선택을 확인하고, 자연 스폰 표본에서 모든 마법 활에 일괄적으로 다섯 개씩 붙지 않는지 대조한다.
* 맑은 낮에 지붕 아래와 밖에서 투구가 있는 스켈레톤과 없는 스켈레톤을 비교한다. 여우에게 익은 열매 덤불과 떨어진 음식을 제공하고, 몹의 블록 변경 규칙을 끈 뒤 수확이나 아이템 획득이 멈추는지 확인한다.

## 조합법과 화로

* 같은 버전에서 두 명을 접속시킨다. 한 명에게만 `/recipe take`와 `/recipe give`를
  실행해 조합법 한 개와 전체 목록을 각각 확인한다. 숨김 상태에서 `/reload`를
  실행하고 플러그인을 다시 불러온다. 상대방의 목록은 바뀌면 안 된다.
  Bedrock은 조합대 목록을 비워도 제련과 양조 데이터가 남아야 한다.
  접속을 끊으면 개인별 표시 설정은 초기화된다.
* Bedrock 운영자가 접속한 채로 조합법을 제공하는 플러그인을 켰다가 끈다.
  재접속이나 `/reload` 없이 `/recipe give`와 `/recipe take` 제안에 플러그인의
  조합법 ID가 추가되고 사라져야 한다. 기본 조합법은 두 번 모두 유지한다.
* 틱을 가속하지 않은 서버에서 Rust와 Wasm 플러그인을 각각 시험한다.
  플러그인을 불러오기 전부터 접속해 있던 사람과 이후 접속자의 조합법을 대조한다.
  등록 실패, 비활성화, 재등록 전후에도 두 목록이 같아야 한다. 회수된 ID로
  조합을 시도하면 재료와 결과 수량이 변하지 않아야 한다.
* 개인 조합창과 작업대에서 같은 재료를 다른 순서로 놓는다. 태그와 특정 아이템이
  겹치는 조합법도 결과와 소비량이 같아야 한다. 인벤토리를 채우고 다른 조합법을
  누른다. 기존 재료를 돌려줄 공간이 없으면 두 곳 모두 원래 상태를 유지해야 한다.
* 생존 인벤토리의 빈칸을 한 칸만 남긴다. 개인 조합창이나 작업대에 석탄과 네더의 별을
  놓고, 가방에는 메아리 조각을 한 개와 두 개로 나눠 둔다. 메아리 조각 하나가 필요한
  조합법을 선택하면 두 재료가 가방으로 돌아오고 조각 한 개가 조합창에 있어야 한다.
  두 묶음의 위치를 바꿔도 결과가 같아야 한다. 기존 재료가 네 종류일 때는
  일반 조각을 두 개씩 세 묶음, 이름 있는 조각을 한 개와 다섯 개로 나눈다.
  최대 수량을 선택하면 일반 조각 여섯 개가 들어가고 이름 있는 조각은 그대로 남는다.
* `tests/interop/plugin_catalog.py`에서 Java 777·778·779로 이름과 설명이 붙은
  보상을 조합한다. `WASM_BOOK_PASS`는 운영자와 일반 플레이어가 받은 목록의
  보상 이름·설명과 등록·해제 시의 항목 수를 검사한다. `/reload` 뒤에도
  조합이 가능해야 한다. 재료를 다시 올리고
  플러그인을 끄면 결과가 사라지고 재료는 남아야 한다. 새 조합도 거절해야 한다.
* 전체 팩의 `full_pack_encounters.py --case interactions`에서 화로·용광로·훈연기
  출력 칸에 이름이 다른 아이템을 넣고 221틱 진행한다. 재료·연료·결과와 경험치
  기록은 변하지 않아야 한다. 일반 출력 대조군은 각각 1·2·2개를 더 생산해야 한다.

## 서버와 테스트 클라이언트

관전자의 청크 생성을 끄고 같은 월드에서 Bedrock과 Java 플레이어의 생존·관전 모드를
맞바꾼다. 활성 구역과 자연 스폰 범위는 생존 플레이어의 현재 청크를 따라가야 한다.
두 명 모두 생존 모드일 때 겹친 청크는 한 번만 센다. 스폰 범위는 시뮬레이션 거리와
관계없이 각 중심에서 8청크까지다. `spawn_rows_match_individually_enumerated_chunks`가
겹치거나 떨어진 구역의 합계를 개별 청크를 센 값과 대조한다.

난파선은 시드 0의 **새 월드**에서 동쪽과 서쪽 진입을 각각 반복한다.
서쪽에서 (235, 62, 144), (224, 62, 145), (219, 61, 142)의 전리품 표와
시드를 확인한다. (223, 59, 145)와 (223, 60, 146)의 계단은 동쪽에서
바로 접근할 때 물에 잠겨야 한다. 지도 전달과 거래는 닫힌 저장본을 복사해
각 프로토콜에서 따로 확인한다. 새 월드 생성과 저장본 재사용의 결과를 구분한다.

후보 검수와 성능 측정을 시작할 때 `python3 tests/interop/check_latest.py`를 실행한다.
Java 공식 정식판 목록, Bedrock Windows·Linux 정식 서버 버전과 테스트 클라이언트의 프로토콜을 대조한다.
버전이 바뀌었거나 공식 목록을 확인할 수 없으면 최신판 결과로 집계하지 않는다.
저장된 목록을 `--metadata-dir`로 대조하면 일치해도 최신 여부는 미검증으로 남는다.
기본 부하 시험은 최신 버전으로 실행하고 구버전 호환성 검사는 따로 기록한다.

측정 예시는 [100명 부하 시험](performance.ko.md)에 있다. 다른 커밋을 검수할 때는 새 실행의 결과를 사용한다. GitHub Actions 실행 요약에서 각 구간의 통과 여부와 목표 시간 차이를 볼 수 있다.

같은 서버 실행 파일로 `tests/interop/java_native.py`와 `tests/interop/edition_packs.py`도 실행한다.
Java 777·778·779에서 기본 레지스트리를 아는 경우와 모르는 경우를 모두 검증한다.
여섯 접속에서 `instant saturation` 결과를 확인한다. 허기 수치가 20 미만으로 떨어지고 포화도가 0이 된 후,
포화 효과로 두 수치가 모두 20으로 돌아와야 한다. 접속 직후의 초기값은 제외한다.
권한 레벨 2 이상인 플레이어로 779의 `set_game_rule` 패킷을 보내 `command_blocks_work`(ID 5)를 끈다.
777과 778로 같은 월드에 접속해 이 값만 바뀌고 `command_block_output`(ID 6)은 유지되는지 확인한다.
시험이 끝나면 원래 값을 복원한다. 자동 검사에서 다루지 않은 버전은 미검증으로 남긴다.

Bedrock 2225·2259에서 암호화한 팩을 받고 원본 이미지와 해시를 비교한다.
Java는 자동 변환, 전용 ZIP, 외부 URL과
잘못된 ZIP 교체 시 이전 파일 유지를 검증한다. Bedrock 원본 없이 로컬 Java ZIP만 켠 경우에는
세 Java 버전에서 파일이 원본과 일치하고 두 Bedrock 프로토콜에서 팩을 받지 않고 입장하는지 확인한다.
실제 앱에서는 기본 텍스처와 Companion 설치 후 플레이어 동작을 버전별로 기록한다.
Java 26.4와 26.4.1에는 같은 `sculith-companion-26.4.jar`를 쓴다.

전체 팩으로 `tests/interop/winter_views.py`를 실행한다. Bedrock 2259에서
방해석 3개로 반 블록 6개, 눈 블록 4개로 눈 벽돌 4개를 만들고 소모한 재료를 확인한다.
Bedrock 2225와 2259에서 먼저 들어온 플레이어와 나중에 들어온 플레이어의 블록 상태,
장비, 드롭과 조합 목록을 대조한다. 채굴 결과는 `loot … mine`으로 블록 25종과
이중 반 블록 5종, 섬세한 손길 조건을 검사한다. 실제 게임 화면의 확인 결과는 따로 기록한다.

[Bedrock 테스트 클라이언트](../tests/interop/bedrock/README.md)를 두 버전으로 빌드한 뒤
같은 서버 실행 파일로 아래 검사를 실행한다. 각 시험은 전체 팩과 임시 평지 월드를 사용한다.

```sh
python3 tests/interop/java_item_wire.py target/release/sculith
python3 tests/interop/java_zombie_wire.py target/release/sculith
python3 tests/interop/java_falling_wire.py target/release/sculith
python3 tests/interop/winter_events.py target/release/sculith /tmp/probe-2225 /tmp/probe-2259
python3 tests/interop/arrow_order.py target/release/sculith /tmp/probe-2225 /tmp/probe-2259
```

* 아이템 9종의 구성 요소를 Java 777·778·779에서 받은 바이트와 대조한다.
* 좀비 주민의 치료 여부와 직업을 세 접속자가 동일하게 받아야 한다. 가루눈에서 좀비가
  변할 때 777에는 새 변환 필드를 보내지 않는다. 778·779에는 변환 시작과 새 개체를 보낸다.
* 철 골렘의 발보다 4칸 높은 위치에 아래를 향한 고드름과 점적석을 각각 매단다.
  지지대를 제거하면 두 골렘의 체력이 각각 100에서 82로 줄어야 한다.
  777은 고드름을 점적석으로 표시한다. 얼음 위의 착지음도 수신 버전별로 확인한다.
* Bedrock 두 버전으로 같은 월드에 접속한다. 고드름·뾰족한 점적석·유황 가시를
  1~3단으로 쌓아 떨어뜨린다. 각 접속자가 18개 개체와 착지 입자·소리 18쌍을 받아야 한다.
  2259의 기준값은 BDS 1.26.71.1에서 관찰한 값이다. 2225에서는 고드름을 점적석으로 바꾼다.
* 성체와 아기 좀비 계열을 가루눈 또는 물에 가둔다. 2259에서 변환음 16회, 2225에서
  지원하는 변환음 6회를 확인한다. 변환 전에는 흔들림과 변신 플래그가 함께 켜져야 한다.
* 실제 앱에서 두 플레이어가 나란히 얼음 위를 걸어 본다. 자신의 발소리가 겹치거나
  옆 사람의 발소리가 빠지지 않는지 확인한다. 패킷 검사만으로 이 항목을 통과 처리하지 않는다.

서버를 두 번 재시작하면서 같은 Java 캐릭터로 26.3 → 26.4 → 26.4.1과 그 반대 순서로
접속한다. 각 회차에서 이름이 다른 두 오버월드의 좌표, 명령 결과, 인벤토리와 리스폰 위치를
확인한다. Bedrock 2225와 2259를 각각 함께 실행한다. 실계정 연결 여부는 공식 앱에서 별도로 확인한다.

보호 블록은 같은 차원의 두 월드에서 따로 검사한다. 편집을 연 뒤 권한을 회수했을 때
표지판의 양쪽 글이 유지되는지, 경계를 가로지른 문·침대·상자를 거부했을 때 블록과 도구가
그대로인지 확인한다. 플러그인 검사에서는 필수 모듈 하나를 빼고 시작한 뒤 무관한 모듈과
명령이 남아 있는지 확인한다. 필수 모듈을 복원한 다음 의존 순서대로 로드하고 역순으로
중지한다. 종료 훅이 실패한 경우 오류 메시지와 실제 활성 목록을 대조한다.

[GitHub Actions의 Rust 검사](https://github.com/SKYRPG8957/Sculith/actions/workflows/rust.yml)에서
검증할 커밋의 브랜치를 선택하고 `verify_candidate`를 켠다. `main`에
`test(release): verify candidate` 다음에 공백과 설명을 넣은 커밋을 푸시해도 같은 검사를 실행한다.
이 경로에서는 Windows ZIP을 업로드하거나 릴리스를 만들지 않는다.

| 항목 | 확인할 기록 |
| --- | --- |
| 빌드 | 서식, Clippy, Rust 단위 테스트, 두 Bedrock 프로토콜과 Java의 패킷 검사 |
| 100명 공유 월드 | `MIXED_INPUT`에서 빌드와 원본 월드 해시 확인. `MIXED_RESULT`에는 매 회차의 TPS와 최악의 연속 100틱 P95가 남는다. |
| OP와 첫 접속 폼 | `OP_INTRO_PASS`에서 첫 접속 폼의 페이지 이동과 OP 부여 직후·재접속·재시작 후 게임 모드 변경을 확인한다. 권한을 회수한 뒤 다시 접속하고 서버를 한 번 더 재시작한다. 두 번 모두 `StartGame`과 `UpdateAbilities`가 일반 회원을 가리키고 `/gamemode creative`가 거부돼야 한다. |
| 명령 목록 | `OP_CATALOG_PASS`에서 OP 세션 3회와 일반 권한 4회의 명령 이름과 구문별 인자 수를 권한별로 대조한다. 패킷의 열거형·별칭·하위 명령 참조 범위도 확인한다. |
| 명령 자동완성 | OP 부여 직후와 재접속·재시작 후에 각각 `OP_CHOICES`를 확인한다. 전체 팩에서는 `/give` 28종, `/setblock` 25종, `/summon`과 `/execute summon` 2종, `/fillbiome` 1종의 새 이름을 일반 표기와 `minecraft:` 표기로 검사한다. 같은 목록에 `web`과 `cobweb`, `standing_sign`과 `oak_sign`, `ender_crystal`과 `end_crystal` 같은 양쪽 이름이 모두 남아 있어야 한다. `OP_CHAIN_PASS`는 Bedrock에서 보낸 `/execute as @s at @s run gamemode creative @s`가 적용됐음을 나타낸다. 실제 앱 표시는 별도로 확인한다. |
| 신규 블록·장비 | `WINTER_VIEW_PASS` 4건을 확인한다. Bedrock 2225와 2259에서 소환 전후 접속한 플레이어가 같은 몹과 양손 장비, 드롭 6개, 신규 블록 25개의 블록 상태를 받는지 확인한다. 렌더링은 게임 앱에서 따로 검사한다. |
| 즉시 재접속 | 퇴장 알림 직후 재시도 없이 로그인하고 `RECONNECT_FIRST_TRY`에서 에메랄드 2개를 확인한다. 저장을 의도적으로 지연한 경우에는 `RECONNECT_DENIED`와 다른 플레이어의 정상 입장을 확인한다. |
| 월드와 플러그인 | 기본 월드와 같은 차원의 별도 월드 저장, 복원, 플레이어 재접속, Rust 플러그인 해제, Wasm 폼과 패킷 처리 확인 |
| 같은 차원의 월드 | `WORLD_COMMAND_PASS`에서 같은 좌표의 서로 다른 블록을 재시작 전후로 확인. `WORLD_RESPAWN_PASS`에서 Java·Bedrock의 개인 리스폰 위치, 경험치와 소지품 확인 |
| 아이템과 엔티티 | Java 순간 이동 후 목적지 9개 청크, Rust 추적·아이템·제작 콜백, Wasm 모델 재시작과 입자 처리 확인 |
| 화살 제거 순서 | `ARROW_ORDER`에서 Java와 Bedrock 두 버전이 한 월드의 화살 512개를 관찰한다. 홀수 위치의 256개를 먼 곳부터 제거한 뒤 나머지 256개를 지운다. 세 클라이언트가 수신한 순서와 서버에 남은 수량을 대조한다. |
| Bedrock 인벤토리 | 요청 ID가 일치하는 응답 뒤에 가방 36칸과 커서가 보정되는지 패킷 수신 순서로 확인. 장비 사용 취소 후에는 머리 장비 칸도 다시 조회한다. |
| 상자 동시 사용 | 두 에디션이 같은 상자에서 아이템 하나를 동시에 가져가도 합계가 1개인지 확인. 월드 실행과 일시 정지 각각 검사 |
| 장거리 이동 | `TRAVEL_PASS`에서 양방향 이동 중 5×5 청크 누락, 미해결 캐시 요청, 위치 되돌림 확인 |
| Windows x64 | `WINDOWS_CANDIDATE`에서 패키지와 실행 파일 해시, 커밋 확인. 설치·업데이트·거절·복구와 네이티브 플러그인 재시작 확인 |
| Bedrock 비교 | `MOVEMENT_RESULT`에서 Sculith와 Dragonfly 각각 세 번의 접속 인원, 틱 처리 시간과 이동 수신 공백 확인 |

인벤토리 검사에서 시간이 초과되면 실패한 플레이어와 실행 옵션, 마지막 응답 ID를
확인한다. 예를 들어 `main=false/1`은 가방 내용이 한 번 도착했지만 해당 요청의
응답 뒤에는 도착하지 않았다는 뜻이다. 테스트 클라이언트는 수신 콜백에서 기록한
순서를 사용하므로 응답보다 앞선 가방 갱신은 해당 요청의 보정으로 인정하지 않는다.

공유 월드의 서버 메모리는 `MIXED_RESULT.server_peak_rss_mib`에서 확인한다.
서버가 시작된 뒤 플레이 종료 지점까지의 최대 상주 메모리다.
`server_cores_play`는 플레이 구간에 사용한 평균 CPU 코어 수다.
이동 비교는 `--host-metrics`로 두 구동기와 봇을 따로 측정한다.
`MOVEMENT_RESULT.host.server`에 가운데 60초의 평균 코어 수와 해당 구간 끝에 가장 가까운
표본까지의 최대 상주 메모리가 기록된다. 측정값이 없으면 미검증으로 둔다.
무효 회차도 `MOVEMENT_DIAGNOSTIC`에서 탈락 이유와 같은 구간의 서버·봇 사용량을 확인할 수 있다.
지형 누락은 해당 회차 JSON의 `initial_terrain_missing_samples`에 최대 8명, 각 8개 좌표까지 기록한다.
시작 전과 첫 시야 변경 전의 수신 개수는 테스트 클라이언트가 패킷을 읽은 순서를 기준으로 센다.
25명과 50명 비교 결과는 100명 검수와 구분한다.

화살을 제거할 때 끊기면 `MIXED_RESULT.cleanup`에서 명령 요청부터 콘솔 응답까지 걸린 시간과
엔티티 수가 감소한 두 틱의 완료 간격을 비교한다. 이 간격에는 다음 틱의 처리 시간도 포함된다.
`between_ticks_ms`는 앞 틱의 종료부터 다음 틱 시작까지의 시간이며 스케줄러 대기도 포함한다.

### 전체 바닐라 팩의 게임플레이

같은 커밋의 서버와 `sculith-vanilla.scpack`을 사용하고 `vanilla-modules=all`을 지정한다.
다른 구동기와 비교할 때는 시드, 난이도, 게임 규칙, 좌표, 장비, 플레이어 수,
시뮬레이션 거리와 관찰 시간을 함께 기록한다. 월드 저장 형식이 다르면 각 서버에서
별도로 월드를 만들고 실제 지형과 구조물 위치부터 확인한다.

`tests/interop/full_pack_damage.py`에서 Java 시험 접속기로 체력 100인 철 골렘 두 마리를 나란히 세우고 공격을 완전히 충전한 뒤 한 마리를 친다.
`MELEE_RESULT` 12행의 주 대상과 옆 대상 피해를 Paper 26.4.1 빌드 94에서 측정한 값과 대조한다.
다이아몬드 검은 7과 1, 날카로움 V를 붙이면 10과 4, 휩쓸기 III까지 붙이면 10과 9.25가 나와야 한다.
`entity::player::melee::tests`는 두 에디션의 공격 재충전과 치명타, 팩 선택과 저장 후 효과 복원을 검사한다.
공식 게임 앱에서의 조작감과 표시는 별도로 확인한다.

일반 난이도에서 새 생존 플레이어의 체력을 11로 낮추고 허기 20, 포화도 5, 소모량 0에서 자연 회복을 켠다.
`full_pack_damage.py`와 `bedrock_survival.py`의 `FOOD_RECOVERY`에서 공식 Java 26.4.1 서버와 같은 순서로 체력이 9번 올라야 한다.
100틱 뒤 체력은 14.5, 허기는 20, 포화도는 0, 소모량은 1이다. 두 접속기 모두 화면에 표시할 체력과 서버 저장값을 대조한다.

| 확인 대상 | 검사 방법과 기록할 값 |
| --- | --- |
| 엔더 드래곤 | 생존 플레이어로 전투에 진입한다. 남은 수정 수와 함께 착지, 숨결, 화염구 발사 시각을 기록한다. 시뮬레이션 거리 4에서 플레이어 반대편까지 날아가도 움직이는지 확인한다. |
| 자연 스폰 | 스포너를 배제하고 네더 요새, 전초기지, 바다 신전 안팎에서 몹 종류와 수를 기록한다. 구조물 후보 목록 검사는 자연 스폰 개체 수 비교와 구분한다. |
| 구조물 생성 | 시드 0에서 사원이 없는 후보 다섯 곳을 기준 데이터와 대조한다. 난파선은 인접 청크의 생성 순서와 로드 상태를 바꿔 바닥 높이, 목재, 계단 모양, 물, 울타리 연결과 문 방향을 비교한다. 정글 사원의 덫은 단차를 타고 올라가는 배선과 교차점도 확인한다. |
| 네더 포털 | `sixteen_nether_round_trips`로 16개 경로마다 도착점과 기둥·양면에서 다섯 번 재진입한다. 반경 끝의 입구, 마지막 접촉 후 0.25칸 더 걸었을 때의 귀환, 더 가까운 기존 포털, 준비 도중 대기 시간이 끝나도 실제 도착 시점에 10틱이 새로 부여되는지를 별도로 검사한다. 운영 월드의 복사본에서는 출입구 좌표와 귀환한 프레임을 각각 남긴다. |
| 폭발과 낙하 | 방어구와 저항 효과를 빼고 폭발 중심과 발 위치 사이의 실제 거리를 기록한다. 체력 20에서 크리퍼와의 거리를 2.875·3·3.125칸으로 고정하고 크리퍼 바로 아래만 흑요석·돌·공기로 바꾼다. 피해는 각각 17.635·16.750·15.885다. 그다음 최대 체력을 100으로 높이고 크리퍼 3칸, 엔드 수정·TNT 2칸에서 평지와 가림벽을 비교한다. 두 에디션에서 Y=130.5의 반 블록 위로 착지해 같은 거리의 TNT 피해도 확인한다. 돌 바닥에 4·10·22칸 떨어지면 체력이 각각 1·7·19 줄어야 한다. 옆 칸에 슬라임 블록을 놓아도 결과가 같아야 한다. 슬라임 블록 위에 직접 착지하면 피해가 없어야 한다. |
| 이글루와 고대 도시 전리품 | `winter_chests.py`가 전체 팩에서 Java 26.4.1로 상자 5개를 연다. Paper 26.4.1 빌드 93을 기준으로 이글루 시드 1450과 851 모두 황금 사과가 나오며, 1450에서만 Flurry 음반이 추가된다. 고대 도시 시드 83·26·55에서는 조각된 영혼 셰일의 가중치 세 칸을 각각 확인한다. 빈칸, 수량, 책의 마법 부여, 물약 종류를 포함해 총 135칸이 일치해야 한다. |
| 주크박스 재생 목록 | `java_native.py`에서 Java 26.3·26.4·26.4.1을 동시에 연결하고 일반 상자를 달고 뗄 때의 블록 상태와 버전별 음반 등록 정보를 비교한다. `content_pack.py`에서는 상자의 세 번째와 스무 번째 칸에 음반을 놓고 서버를 재시작한다. 현재 음반과 재생 순서가 복원되고 다음 음반을 꺼냈던 칸에 이전 음반이 한 장만 남는지 확인한다. 게임 앱의 표시와 소리는 별도로 확인한다. |
| 주크박스 메뉴 | Java 26.3, 26.4, 26.4.1에서 각각 두 명이 같은 상자를 연다. 26.3에는 일반 상자 메뉴 2가 열리고, 26.4 계열에는 재생 목록 메뉴 8과 선택 위치가 온다. 일곱 번째 칸의 돌을 음반으로 바꾸고 재생을 시작한다. 6명 모두 같은 빈칸을 받고, 재생 목록을 지원하는 4명만 새 위치 6을 받아야 한다. |
| 발사기 동작 | 같은 상자에서 `stone[dispense_behavior="minecraft:tnt"]`와 `stone[!dispense_behavior]`를 나란히 보낸다. `java_native.py`는 26.4 계열에서 속성 45의 추가·삭제를, 26.3에서는 둘 다 생략된 슬롯 전체를 확인한다. 저장 후 서버를 재시작하고 각 버전에서 상자를 다시 열어 프리셋, 제거한 속성, 빈 동작 목록이 각각 그대로인지 확인한다. Bedrock에서는 주크박스 위 상자에서 아이템 한 개를 꺼내 원래 묶음에 합친 뒤 발사기 설정이 남았는지 확인한다. 앞 상자가 가득 찬 경우, 상자가 없는 경우, 플러그인이 아이템 생성을 취소한 경우의 남은 수량도 검사한다. |
| 아이템 이름 | Java 26.4.1의 `HashOps.CRC32C_INSTANCE`로 얻은 한글, 조합 문자, 이모지와 긴 문자열의 검사값을 확인한다. UTF-16 대리 쌍이 버퍼 경계에 걸친 경우도 검사한다. |
| 늪지와 달 | `full_pack_encounters.py --case swamps`로 Y=64에서 보름과 삭을 비교한다. 늪지와 맹그로브 늪지에서는 보름에만 슬라임이 나와야 한다. 평원에서는 두 번 다 0마리여야 하며 다른 적대적 몹이 생성되는지도 확인한다. |
| 몹 생성기 | 블록과 광산 수레에 각각 22가지 조건을 적용한다. 한 번에 24마리를 시도해도 주변 개체 상한을 지켜야 한다. 지정한 위치가 막히면 생성을 보류하고, 다음 몹을 선택할 때도 색과 밝기 조건을 보존해야 한다. 관전자만 있을 때는 멈춰야 하며, 하늘빛과 블록빛을 따로 판정해야 한다. 평화로움에서는 밝기 제한을 없애도 좀비가 나오면 안 된다. |
| 상태 효과 | 정지한 월드에서 효과 10종을 한 틱씩 전진시켜 체력, 흡수량, 남은 시간과 아이콘을 검사한다. 1초 저항이 끝난 직후에는 Java와 Bedrock 양쪽에서 피해 4를 받아 체력이 100에서 96으로 줄어야 한다. |
| 시계와 바이옴 명령 | `full_pack_encounters.py --case environment`로 시각 지정 후 총 경과 시간과 달 주기를 확인한다. 같은 명령에 `store result score`와 `store success score`를 연결해 시각 0 지정 성공과 이미 해당 시각인 경우의 실패를 구분한다. 엔드의 시계가 1번으로 전달되고 오버월드가 그대로인지 확인한다. 네더에서는 시계를 명시해야 한다. 바이옴은 한 칸 수정, 음수 좌표, `replace`, 변경 없는 명령과 변경 한도를 검사한다. |
| 얼음 동굴 | `ice_caves_java.py`로 시드 0의 일반 월드에서 좌표 (4480, −8, −832)를 포함하는 청크를 받는다. Java 26.4와 26.4.1의 얼음 동굴, 26.3의 얼어붙은 바다 표시를 비교한다. 한 칸과 섹션 경계를 걸친 구역을 수정해 즉시 반영, 재접속, 재시작 후의 결과를 비교한다. 같은 한 칸을 다시 칠하면 패킷을 더 보내지 않아야 한다. 26.3은 섹션당 64칸, 26.4와 26.4.1은 4,096칸을 모두 읽는다. 9가지 이상의 바이옴이 섞인 시험 섹션에서 전자는 7비트 직접 번호, 후자는 4비트 팔레트 인덱스를 쓴다. |
| Bedrock 겨울 블록 | 2259에서 새 블록 25종의 상태 2,115가지를 한 섹션에 `setblock strict`로 넣는다. 일반 배치로 만들 수 없는 상태도 포함한다. 블록과 물의 전송 번호를 따로 읽고 변경 패킷, 바이옴 변경에 따른 청크 재전송, 재접속과 재시작에서 같은 순서로 비교한다. 실제 앱에서는 위아래 반 블록, 계단 모서리와 담장 기둥, 고인 물의 표시를 확인한다. |
| Bedrock 바이옴 저장 | `ice_caves_bedrock.py`로 2259와 2225에서 각각 바이옴 목록, 청크 수정 전후와 재시작 뒤의 팔레트를 읽는다. 가로·세로·높이 6칸씩 바꾼 216칸과 인접한 평원을 구분한다. 얼음 동굴의 번호는 2259에서 196, 2225에서 46이다. 게임 앱에서는 첫 접속과 재접속 후 색과 안개가 자연스럽게 이어지는지도 확인한다. |
| 일반 월드 생성 | 시드 0의 새 월드에서 Paper 26.4.1 빌드 93이 만든 청크와 `assets/tests/stage_hashes.json`의 다섯 좌표를 대조한다. 지형을 깎은 직후와 구조물·장식을 놓은 뒤를 구분하고, 원점처럼 주변 청크가 먼저 생성된 경우는 순서와 차이를 따로 기록한다. 기존 월드에는 이 비교를 적용하지 않는다. |
| 동굴 지형 | Paper 26.4.1 빌드 93과 같은 시드 0의 네 청크에서 장식이 놓이기 전의 얼음·방해석·유황·진사 위치를 확인한다. 최종 지형의 얼음 결정, 고드름, 유황 샘 및 광물 분포는 장식 전 검사와 나누어 기록한다. |
| 난파선 상자와 탐험 지도 | `explorer_maps.py`로 시드 0의 난파선에 서쪽에서 접근한다. Java 779에서 보급 상자와 지도 상자의 54칸을 Paper와 대조한다. 가죽 장화는 폭발 보호 I, 수프 두 개는 각각 실명 100틱이어야 한다. 지도를 손에 든 뒤 재시작해서 보물 좌표 (9, -343)와 128×128 이미지가 유지되는지 확인한다. Java가 돌려놓은 지도를 Bedrock 2259·2225에서 상자로부터 꺼내고 서버를 한 번 더 재시작한다. 상자·단축칸·거래 결과의 지도 종류 값 5와 위치 표시 속성을 검사한다. 첫 전송과 재요청의 픽셀, 표식 번호 4와 흰색 RGBA 값을 확인하고 Java 단축칸과 상자에 복제품이 남지 않았는지 확인한다. 실제 앱의 표식 렌더링은 별도로 확인한다. |
| 지도 지급과 거래 | `explorer_maps.py`에서 돌 블록에 대한 `/loot insert`가 실패한 뒤 통에 같은 종류의 지도를 두 장 넣는다. 두 지도에 연속된 번호가 붙고 재시작 뒤에도 따로 남아야 한다. Bedrock은 거래 전용 결과 칸과 일반 제작 결과 칸을 차례로 사용한다. 두 번 모두 에메랄드와 나침반이 차감되고 창을 닫았다 열어도 매진 상태가 유지돼야 한다. |
| Java 단축바와 데이터팩 | `creative_songs.py`에서 777·778·779의 기본 팩 인식 여부를 바꿔 6번 접속한다. 서버가 저장할 수 없는 데이터팩 곡을 요청하면 기존 슬롯을 복원하고 다음 편집과 핑을 처리해야 한다. |
| 거래 도중 강제 종료 | `merchant_recovery.py`가 생존 모드에서 에메랄드 24개와 나침반 2개를 올린다. 거래창이 열린 채로 저장을 마친 임시 서버를 강제 종료한다. 구매 전에는 재료가 전부, 한 번 구매한 후에는 에메랄드 12개와 나침반 1개, 다이아몬드 1개가 있어야 한다. 각각 두 차례 재시작해 결과 미리보기나 이미 돌려받은 재료가 늘어나지 않는지 확인한다. |
| 지도 이동 직후 강제 종료 | `explorer_map_checkpoint.py`가 임시 월드에서 난파선 지도를 단축바로 옮기고 저장 완료 로그를 기다린다. 플레이어가 접속한 상태에서 시험 서버만 강제 종료한다. 재시작 후 상자와 인벤토리, 지도 번호 0과 표식, 16,384픽셀 해시, 다음 지도 번호 1·2를 확인한다. |
| 저장 중 지도 발급 | 이중 상자의 두 번째 지도에 필요한 지형을 저장하는 동안 호퍼로 접근한다. 두 전리품 키와 시드, 기존 슬롯이 보존돼야 한다. 저장 후 다시 열어 지도 두 장의 목적지와 번호를 확인한다. 같은 조건에서 수레와 장식된 도자기도 검사한다. |
| 지도 제작자 거래 | `cartographer_trades.py`에서 3단계 지도 제작자가 직접 생성한 두 거래의 재료와 목적지·지도 ID가 Java 재접속과 서버 재시작 뒤에도 같은지 확인한다. 난파선 시험에서 얻은 지도 ID를 사용해 시험용 거래를 만든다. Bedrock 두 버전에서 에메랄드 12개에 수요 할증 3개와 나침반 한 개가 표시되는지 확인한다. 에메랄드 30개와 나침반 2개로 지도 두 장을 연속 구매한다. 첫 구매 직후 재료가 15개와 1개 남아야 한다. 새 결과 칸 ID로 다시 구매하고 재료가 모두 소진됐는지 확인한다. 두 장의 지도 ID는 미리보기와 같고 거래창을 다시 열면 품절이어야 한다. |
| 신호기 | 두 플레이어가 열었을 때 결제 칸이 분리되는지 확인한다. 한 명이 결제하면 두 플레이어가 같은 효과를 받아야 한다. 이전 창의 닫기 패킷을 늦게 보내도 새 창과 결제 아이템이 유지돼야 한다. 취소, 지붕, 피라미드 높이 변경도 검사한다. 결제 전후에 저장하고 다시 열어 미사용 아이템이 한 개만 돌아오는지, 사용한 아이템은 소모됐는지 확인한다. |
| 활성화 레일 | `content_pack.py`에서 돼지를 태운 수레가 전원이 꺼진 레일에서 2틱 동안 탑승을 유지해야 한다. 레일 아래를 레드스톤 블록으로 바꾸면 3틱이 정상 진행되고 돼지와 수레가 따로 남아야 한다. |
| 수직 호퍼 | `content_pack.py`에서 상자 위에 호퍼 두 개를 설치하고 맨 위에 돌 3개를 넣는다. 위 호퍼부터 설치하면 8·16·24틱, 아래부터 설치하면 9·17·25틱에 상자의 돌이 한 개씩 늘어난다. 두 호퍼를 걷어 내고 같은 위치에 위부터 다시 설치하면 처음과 같은 결과가 나와야 한다. |
| 호퍼·센서 | `python3 tests/interop/content_pack.py <서버 경로>`로 임시 월드를 만든다. 저장을 켜고 월드를 멈춘 뒤 `/tick sprint`로 진행한다. `HOPPER_RESULT`에서 80·81·88·89·160·161·240·241틱의 상자 수량은 10·11·11·12·20·21·30·31개다. 남은 대기 시간은 1틱과 8틱이 번갈아 나와야 하고 호퍼와의 합은 매번 32개여야 한다. 철 다락문 진동, 양털 차단, 맑은 날 정오와 자정의 출력 15·0도 확인한다. |
| 대량 블록 변경 | `FILL_RESULT`에서 16×16×16 영역에 돌을 채우고 비우는 작업을 3회씩 비교한다. `console_ms`는 틱이 멈춘 임시 월드에서 명령 전송부터 성공 응답 확인까지 걸린 시간이다. 5ms 간격으로 로그를 확인하므로 틱 처리 시간과 구분한다. |
| 물약과 규칙 | 전체 팩에서 연장 독·재생의 기본 지속 시간은 90초다. 빈 배고픔 칸을 남긴 상태에서 포화 효과의 1회 적용과 5틱 적용을 각각 확인한다. 새 기본 월드의 개체 밀집 제한 24와 기존에 저장한 0을 재시작 후 구별한다. |
| 지형과 이동 | 사원과 난파선은 같은 시드의 새 청크에서 지표 높이, 위치와 목재를 기록한다. `content_pack.py`의 `RAIL_RESULT` 네 줄을 확인한다. 벽에 붙여 정지시킨 수레는 전동 레일에서 동서남북 네 방향 모두 벽에서 멀어진다. 10틱 뒤 진행 축의 이동 거리와 Paper 26.4.1의 측정값 2.09141442칸의 차이가 0.00002칸 미만이어야 한다. 벽을 향해 속도를 내던 수레도 충돌한 다음 틱부터 반대 방향으로 움직여야 한다. 새 소·양·돼지의 기본 이동 속성은 각각 0.20·0.23·0.25다. |

회귀 검사는 임시 월드에서 실행한다. `content_pack.py`의 `BLAST_RESULT`는 보통 난이도에서
흑요석 바닥에 선 체력 100의 철 골렘을 사용한다. 크리퍼 3칸, 엔드 수정과 TNT 2칸의
피해 기준은 각각 16.750·65.167·37.742이고 허용 오차는 0.001이다. 같은 폭발의 반대쪽
3칸 거리에 높이 3의 흑요석 벽으로 가린 대상은 피해 1을 받아야 한다. 플레이어 피해는
별도로 측정한다. `SPEED_RESULT`에서는 소의 속성만 0.375로 바꾸고 세 동물의 값을
재시작 후 다시 읽는다. 실제 이동 거리에는 AI와 지면도 영향을 준다.

생존 플레이어 검사는 시드 0, 보통 난이도, 전체 팩을 쓴다. 최신 Java 프로토콜에 Bedrock을 함께 접속시켜 두 에디션의 피해와 포화 효과를 비교한다.
각 명령은 빈 임시 폴더에 별도의 월드를 만든다. 공식 게임 앱의 화면이나 FPS는 측정하지 않는다.

```sh
probe_dir=$(mktemp -d)
(cd tests/interop/bedrock && go build -mod=readonly -o "$probe_dir/probe-2225" .)
(cd tests/interop/bedrock/protocol-2259 && go build -mod=readonly -o "$probe_dir/probe-2259" ..)
for protocol in 2259 2225; do
  python3 tests/interop/bedrock_survival.py target/release/sculith "$probe_dir/probe-$protocol" "$protocol" --check-blast-effects
  python3 tests/interop/bedrock_survival.py target/release/sculith "$probe_dir/probe-$protocol" "$protocol" --portal-pairs 1 14
  for distance in 4 9; do
    python3 tests/interop/bedrock_survival.py target/release/sculith "$probe_dir/probe-$protocol" "$protocol" --end-simulation "$distance"
  done
done
python3 tests/interop/full_pack_damage.py target/release/sculith --rounds 3
python3 tests/interop/full_pack_encounters.py target/release/sculith --case interactions
python3 tests/interop/full_pack_encounters.py target/release/sculith --case structures
python3 tests/interop/full_pack_encounters.py target/release/sculith --case natural --rounds 3
python3 tests/interop/full_pack_encounters.py target/release/sculith --case swamps --rounds 3
python3 tests/interop/full_pack_encounters.py target/release/sculith --case spawners
python3 tests/interop/full_pack_encounters.py target/release/sculith --case effects
python3 tests/interop/full_pack_encounters.py target/release/sculith --case environment
python3 tests/interop/full_pack_encounters.py target/release/sculith --case portals --pairs 16
python3 tests/interop/full_pack_encounters.py target/release/sculith --case shared
python3 tests/interop/full_pack_encounters.py target/release/sculith --case edge
python3 tests/interop/full_pack_encounters.py target/release/sculith --case dragon --simulation 9
python3 tests/interop/full_pack_encounters.py target/release/sculith --case dragon --simulation 4
python3 tests/interop/full_pack_encounters.py target/release/sculith --case breath
```

* 낙하는 체력 20에서 4·10·22칸을 이동시킨다. 착지 후 서버와 수신 패킷의 피해가 각각 1·7·19이고 위치 보정이 없어야 한다. 폭발은 방어구 없이 체력 100으로 높여 한 번의 피해를 전부 측정한다. 물약은 마신 직후 효과 패킷의 종류·단계·시간을 읽고 서버의 남은 시간을 조회한다.
* `bedrock_survival.py`에서 두 플레이어가 같은 발판에 차례로 착지한다. 흑요석 위 폭발은 중심을 기준으로 두 플레이어를 반대쪽 등거리에 세우고 같은 폭발에 대한 서버 체력, Java 체력 패킷과 Bedrock 속성 패킷을 대조한다. Bedrock에서 허기와 포화도가 내려간 뒤 포화 효과로 둘 다 20까지 회복되는지 확인한다.
* `--check-blast-effects`로 크리퍼·엔드 수정·TNT의 폭발 위치마다 Bedrock 입자 이벤트와 폭발음이 각각 한 번 오는지 확인한다.
* `--portal-pairs 1 14`로 두 에디션의 생존 플레이어가 같은 포털을 차례로 왕복한다. Bedrock의 차원 전환 좌표, 눈높이를 반영한 이동 패킷과 Java의 도착 좌표를 대조한다. 도착 청크를 직접 해석해 발밑의 흑요석과 두 칸의 포털 블록을 확인한다. 각 왕복 후 두 플레이어가 입구를 벗어나야 다음 이동의 대기 시간이 줄어든다.
* `--end-simulation`을 지정하면 Java 생존 플레이어가 엔드 중앙에서 드래곤의 공격을 유도한다. 옆에 선 Bedrock 관찰자가 받은 드래곤, 수정 10개, 화염구, 효과 구름의 ID를 Java와 대조한다. 착지 후 울음소리 패킷도 확인한다. 화염구 발사음은 발사 위치가 멀면 들리지 않아 수신 횟수만 기록한다.
* `livestock`은 돌바닥에서 8칸 떨어진 소와 양은 밀로, 돼지는 당근으로 유인한다. 소환 12틱 후부터 8틱 동안 측정한 속도를 Paper 26.4.1 빌드 93에서 측정한 소 0.13766, 양 0.14099, 돼지 0.19824칸/틱과 대조한다. 속도 차이는 0.0005칸/틱까지 허용한다. 각 3회 모두 통과해야 하며 분모는 `time query gametime`의 차이다.
* `structures`는 시드 0에서 원점 기준으로 사막 피라미드, 정글 사원, 늪지 오두막, 난파선을 찾는다. 각 지점의 청크가 열린 뒤 사막 피라미드 지붕과 지하실의 수상한 모래, 함정과 배선, 울타리, 계단과 문의 상태를 확인한다. 기존 월드에서 이미 생성한 청크는 검사에 쓰지 않는다.
* 정글 사원에서는 두 발사기의 방향과 전리품 시드를 대조한다. 전원을 한 번씩 넣으면 북쪽을 향한 발사기에는 화살 5개, 서쪽을 향한 발사기에는 8개가 남아야 한다. 각 발사기에서 한 발이 나왔는지 확인하고 재시작 후 남은 수량을 슬롯별로 비교한다.
* `interactions`에서는 옆 청크에서 걸을 때 센서의 진동 주파수를 읽는다. 돌 위에서는 1, 양털 벽이나 양털 바닥이 있으면 0, 다시 돌 위에서는 1이어야 한다. 한 칸에 소를 가두고 80틱을 진행한다. 기본 제한에서 24마리는 유지되고 25마리는 줄어야 한다. 제한을 0으로 바꾸면 25마리도 유지된다.
* 자연 스폰은 바다 신전, 전초기지, 네더 요새에서 시뮬레이션 거리 6으로 검사한다. 주변 16칸의 스포너를 제거하고, 매회 스폰을 끄고 기존 몹을 정리한 뒤 30틱을 더 진행한다. 대상이 0마리인지 먼저 확인하고, 200·600·1,200틱째 반경 128칸의 개체 수를 기록한다. 마지막 시점의 개체 수는 누적 생성 수와 다르다.
* 포털은 평지에서 320칸씩 떨어진 입구를 사용한다. 양쪽 차원에서 대기 시간을 거친 뒤 실제 차원 전환과 복귀 좌표를 확인한다. 별도의 `shared` 검사에서는 입구 두 개에 네더 출구가 하나다. 양수·음수 좌표 양쪽에서 복귀할 때 출구의 환산 좌표에 가장 가까운 입구가 선택되어야 한다.
* `edge` 검사는 시드 0의 (4184, 100, 8)에 문을 만든다. 네더의 도착 위치에서 Z 방향으로 0.73칸 비켜 진입해도 원래 문으로 돌아와야 한다. 입구 탐색 범위는 오버월드 128칸, 네더 16칸이다.
* 드래곤은 수정을 깨지 않고 중앙 근처에서 관찰한다. 6,100틱 동안 착륙과 이륙, 착지 중 숨결 구름, 화염구를 모두 받지 못했다면 최대 20,100틱까지 관찰한다. `DRAGON_RESULT`의 `live_phase`는 서버의 현재 단계다. 다른 구동기와 빈도를 비교할 때 관찰 시간을 맞춘다.
* `breath`는 착지한 드래곤이 숨결을 내뿜는 도중 월드를 저장하고 재시작한다. 드래곤과 구름의 UUID, 구름 소유자, 공격 횟수와 경과 틱을 대조한다. 16틱 뒤에도 구름은 하나여야 하며 원래 공격의 200번째 틱에 사라져야 한다. 네 번째 공격이면 드래곤은 이륙하고 그 전에는 다음 대상을 찾는다.

```sh
cargo test --locked -p sculith-core --lib -- \
  dragon_contact_uses_the_jaws_and_wings_and_pauses_on_hurt \
  plugins_can_redirect_or_cancel_wing_push_without_cancelling_contact_damage \
  dragon_wings_hit_before_the_neck_when_a_target_overlaps_both \
  initial_pillar_beam_starts_at_zero_and_protected_crystal_resets_on_abort \
  unloaded_ritual_crystals_pause_until_the_entity_chunk_returns \
  a_cold_pillar_releases_only_ritual_protection_when_the_fight_ends \
  crystal_beams_retarget_and_clear_for_both_bedrock_protocols \
  rebuilding_a_cold_pillar_waits_for_its_protected_crystal \
  old_ritual_save_restores_only_finished_pillars_and_keeps_its_cursor \
  end_progress_keeps_four_crystals_and_does_not_restock_gateways \
  end_crystals_restore_fire_without_overwriting_plugin_edits \
  crystals_leave_overworld_obsidian_unlit \
  full_pack_fortress_uses_the_last_local_slot_across_overlapping_spawn_areas \
  equally_distant_exits_compare_portal_cells_before_frame_floors \
  locked_and_cancelled_beacons_only_count_successful_opens \
  stationary_entities_recheck_contacts_and_rain_at_both_heights \
  mixed_depth_current_has_the_same_direction_across_chunk_boundaries \
  update_fluid_interaction_returns_water_before_lava_without_deadlock \
  block_collisions_and_is_space_empty_handle_chunk_borders_and_unloaded_chunks \
  first_end_arrival_builds_both_halves_of_the_platform \
  wind_charges_and_snowballs_reach_the_perched_head_in_flight \
  explosions_hit_each_dragon_part_without_stacking_on_the_body \
  only_the_linked_end_crystal_heals_and_hurts_the_dragon \
  fresh_orbit_reaches_both_attacks_without_a_crystal_hit \
  live_projectiles_use_the_perched_head_and_miss_empty_wing_space \
  dragon_attack_cues_reach_both_bedrock_protocols_in_phase_order \
  powered_rails_launch_stopped_carts_away_from_the_end_stop \
  default_rail_writes_connect_both_ends_before_power_updates \
  java_dragon_hits_recheck_part_reach_and_reloaded_identity \
  bedrock_dragon_hits_use_reachable_parts_of_the_reported_actor \
  perched_breath_checks_the_disk_height_cooldown_and_dragon_owner \
  short_view_fight_reopens_the_same_dragon_and_releases_its_chunk \
  reactivated_shot_keeps_its_course_without_relaunching_drops \
  a_legacy_end_recovers_the_fight_without_restocking_destroyed_crystals \
  a_spike_crystal_survives_discovery_during_a_viewer_handoff \
  late_bedrock_viewers_get_active_breath_at_the_wait_boundary_and_after_reload \
  parked_death_reopens_at_tick_160_and_finishes_the_first_fight_once \
  death_saves_preserve_the_approach_and_respect_restored_health \
  full_pack_structure_clusters_survive_reopening_seed_zero \
  survival_roster_samples_seed_zero_structure_monsters \
  watched_monsters_use_slots_only_while_in_simulation \
  peaceful_permissions_cover_the_registered_entity_types \
  peaceful_tick_releases_the_monster_cap_for_fortress_spawns \
  peaceful_population_rules_apply_before_summoning_or_editing_spawners \
  only_committed_explosions_reach_a_sensor_across_chunk_edges \
  chest_lid_vibrates_only_for_first_and_last_non_spectator \
  vertical_landings_vibrate_once_unless_sneaking_or_on_wool \
  cramming_path_discards_player_push_checks_before_a_remount \
  player_only_push_matches_both_ordered_collision_halves \
  actor_expansion_releases_the_queue_and_preserves_the_receive_boundary \
  grouped_summons_keep_distinct_actors_and_only_pair_ready_viewers \
  unpublished_arrow_metadata_matches_pairing_and_tracks_only_later_edits \
  shared_started_burning_or_preinitialized_arrows_use_the_ordinary_tracker \
  sixteen_nether_round_trips \
  return_search_scales_the_last_contact_before_the_next_move \
  a_loaded_portal_beats_a_farther_indexed_frame_before_the_next_scan \
  partial_charge_follows_the_current_frame_and_destination \
  nested_portal_riders_move_once_and_reload_only_at_the_exit \
  a_busy_snapshot_defers_the_whole_tree_and_a_duplicate_rejects_it \
  saved_passenger_conflict_prevents_the_entire_portal_transfer \
  simultaneous_arrivals_reuse_the_first_completed_frame \
  mixed_riders_remount_only_after_both_world_changes_commit \
  delayed_portal_arrivals_refresh_both_players_at_commit \
  a_waiting_portal_trip_stops_before_shutdown_joins_world_tasks \
  ordinary_portal_return_stays_in_the_loaded_column \
  a_single_in_range_portal_column_finds_both_maximum_width_frames \
  reachable_edge_sites_still_beat_a_fallback \
  existing_portals_still_use_distance \
  completed_portal_charge_expires_before_the_return_trip \
  mixed_survival_falls_from_teleports_count_the_same_distance \
  floor_blasts_damage_both_survival_players_at_equal_range \
  mixed_slab_landings_keep_the_bottom_row_of_tnt_exposure \
  beacon_placement_payment_and_effects_on_native_protocols \
  java_beacon_clicks_stay_with_the_original_payment_slot \
  potion_and_beacon_in_either_order_resume_after_player_reload \
  a_hidden_beacon_pulse_sends_one_modify_when_the_potion_expires \
  saturation_command_counts_ticks_across_save_and_clear_on_both_editions \
  living_targets_use_ticks_for_healing_and_seconds_for_speed \
  java_and_bedrock_drinks_require_the_original_hand_and_stack \
  java_and_bedrock_drinks_respect_callbacks_before_and_after_commit \
  cancelled_and_stale_potion_throws_leave_both_hands_uncharged \
  native_potion_throws_preserve_payload_and_charge_exactly_one_use \
  splash_uses_box_distance_projectile_age_and_two_blocks_of_vertical_reach \
  splash_rounds_before_the_twenty_tick_cutoff_and_keeps_infinite_effects \
  both_water_bottles_extinguish_nearby_actors_and_douse_the_struck_face \
  lingering_potion_tracks_the_owner_and_refreshes_at_ticks_ten_and_thirty \
  cloud_callbacks_see_the_reachable_disk_before_any_cost_is_charged \
  cancelled_and_filtered_cloud_pulses_only_charge_accepted_targets \
  mud_counts_one_water_bottle_use_and_other_clicks_pass_on_both_editions \
  paid_beacon_pulses_after_cold_pump_restart_without_reopening \
  private_offers_survive_player_saves_and_retire_with_the_paid_selection \
  unloading_a_live_column_preserves_its_actor_after_save_and_restart \
  failed_move_save_preserves_the_last_source_image_on_shutdown \
  pending_checkpoint_does_not_park_shutdown_on_a_cold_column \
  unreadable_entity_column_keeps_live_actors_and_fails_the_save \
  ticks_that_can_touch_the_same_things_keep_list_order \
  full_storage_preserves_the_cursor_and_one_deferred_offer
cargo test --locked -p sculith-world --lib -- temple shipwreck swamp_hut connections:: generation_cache_does_not_wrap portal_columns cold_fortress_lookup saved_starts
cargo test --locked -p sculith-world --lib -- \
  actor_discovery_waits_for_the_first_save_during_retirement \
  actor_records_require_coordinates_and_a_list_of_compounds \
  negative_actor_probe_leaves_a_restored_region_visible \
  failed_read_keeps_generation_blocked_and_releases_only_dependent_waiters \
  a_chunk_pointing_into_the_header_is_unreadable \
  overlapping_sectors_preserve_both_slots_and_leave_the_next_one_readable \
  missing_external_terrain_survives_a_checkpoint_and_reloads_after_repair \
  unreadable_actor_record_never_publishes_an_empty_save \
  actor_probe_distinguishes_a_directory_error_from_a_missing_region \
  pump_rejects_invalid_slots_and_reads_neighbors_without_rewriting \
  sparse_pump_ranges_bound_memory_and_refuse_a_wrapping_tail \
  allocation_takes_the_smallest_hole_that_fits \
  imported_portal_positions_survive_neighbor_saves_and_legacy_edits \
  malformed_portal_records_never_default_to_the_origin \
  a_partial_portal_record_does_not_block_other_chunks_or_regions \
  matching_slot_in_another_region_does_not_allow_overwrite \
  bad_poi_extent_keeps_nearby_portals_visible_and_edits_pending \
  unsupported_portal_slots_fail_before_replacing_the_region
```

월드 손상 검사는 별도 임시 폴더를 사용한다. 깨진 청크를 요청했을 때 원본을 새 지형이나 빈 엔티티 목록으로 덮어쓰면 실패다.
같은 지역 파일의 정상 청크는 계속 읽을 수 있어야 한다. 저장을 시도한 뒤 원본 바이트를 대조하고,
서버를 멈춘 상태에서 파일을 복원한 다음 다시 열어 저장했던 블록과 엔티티를 확인한다.
몹을 다른 지역으로 옮긴 뒤 목적지 파일 손상으로 저장에 실패하면 출발지 파일은 그대로여야 한다.
서버를 재시작해 마지막으로 저장한 위치에서 같은 UUID의 몹이 한 마리만 남는지 확인한다.
정상 파일에서는 몹이 있는 청크를 내리고 저장한 뒤 서버를 다시 열어 개체 수와 UUID를 대조한다.
[파일 복구 순서](worlds.md#recovering-an-unreadable-region)를 따른다.

난이도 전환은 복사한 월드에서만 검사한다. 평화로움으로 바꾸면 이름을 붙인 좀비와 치료 중인 좀비 주민도 사라진다.
피글린과 셜커는 남아야 한다. 스포너에 블레이즈 생성 알을 쓰면 기존 설정과 알 수량이 유지돼야 한다.
보통 난이도로 되돌리면 사라진 몹의 자리에 새 몹이 생길 수 있다. 없어진 몹은 복구되지 않는다.

전체 팩에서 새로 생성한 소·양의 이동 속성은 각각 0.2와 0.23이다. 이동 거리는 경로와 지형의 영향을 받으므로 같은 지형, 같은 목표로 별도 검사한다.

센서와 소환 가능한 비명체를 같은 높이에 8칸 간격으로 둔다. 보통 난이도에서 비명체 반대편 4칸 지점에 선 플레이어가 걸으면 센서까지 4틱, 비명체까지 8틱이 더 걸린다. 비명체를 9칸 떨어뜨리거나 사이를 양털로 막으면 울리지 않아야 한다. 경고 대기 시간이 지난 뒤 다시 시험한다.

센서가 있는 청크에 이웃한 8개 중 한 곳을 시뮬레이션 범위 밖으로 두면 도착 시각이 지나도 신호는 대기한다. 저장하고 다시 열어 9개 청크를 모두 활성화하면 다음 틱에 한 번만 반응해야 한다. 센서가 있는 청크를 `/forceload`나 Bedrock `/tickingarea`로 계속 활성화한 경우에는 이웃 청크가 없어도 반응한다.

두 번째 센서를 첫 센서에서 7칸 떨어진 곳에 놓고 그 방향의 첫 센서 옆에 자수정 블록을 둔다. 반대편 4칸 지점의 발소리는 두 번째 센서의 직접 감지 범위를 벗어난다. 자수정이 있으면 10틱 뒤에 두 번째 센서의 비교기가 1을 가리키고, 돌로 바꾸면 0이어야 한다.

`full_pack_encounters.py --case interactions`는 센서에서 3칸 떨어진 곳에서
생존 플레이어가 소와 갑옷 거치대를 때리고 액자에서 아이템을 꺼내는 상황을 확인한다.
소의 피격·사망 주파수는 7·15이고 비명체의 경고 단계는 그대로여야 한다.
갑옷 거치대의 첫 타격·파괴 주파수도 7·15다. 액자는 아이템만 빼면 11이다.
이 세 경우는 비명체가 울리며, 매번 대기 시간 200틱이 지난 뒤에 다음 상황을 시험한다.

스컬크 센서에서 4칸 떨어져 제자리 뛰기를 하면 착지 4틱 뒤 비교기가 2를 가리켜야 한다.
돌 바닥 옆에 슬라임 블록이 있어도 착지 신호가 전달돼야 한다.
웅크려 착지하거나 양털 위로 내려오면 반응이 없어야 한다. 가만히 서 있을 때는 추가 신호가 생기지 않아야 한다.

센서에서 4칸 떨어진 상자를 두 명이 열고 차례로 닫는다. 처음 열면 주파수 10, 마지막으로 닫으면 9여야 한다.
각 동작 사이에 센서가 비활성으로 돌아올 때까지 기다린다. 같은 거리의 폭발은 4틱 후 주파수 15로 전달되고
양털로 가리거나 폭발이 취소되면 전달되지 않아야 한다.

검색 도중 가까운 청크의 포털 등록이 끝나도 먼 포털로 이동하지 않아야 한다.
청크 중앙의 일반 문으로 귀환할 때는 주위 청크를 새로 생성하지 않아야 한다.
폭 21칸인 문은 탐색 범위에 한 열만 걸쳐도 양쪽 끝에서 동일한 문으로 인식해야 한다.
두 플레이어가 근처에서 처음 포털을 통과하면 도착지에 문이 하나만 생겨야 한다.
동물이 세 겹으로 탑승한 상태로 이동할 때는 개체 ID, 추적 상태, 방향과 속도를 확인한다.
서버를 다시 열었을 때 탑승 관계와 UUID가 도착 월드에 한 번만 복원돼야 한다.
두 에디션의 탑승자는 도착 월드에 등록된 뒤 원래 타고 있던 개체에 다시 타야 한다.
Java 전송 기록에서 리스폰 한 건과 그 뒤에 온 도착 좌표를 확인한다.
Bedrock은 본인 ID로 온 순간이동 한 건에서 눈높이 보정을 빼고 도착 지점의 발 좌표를 비교한다.
도착할 문을 만들려고 기다리는 동안 서버를 종료하면 이전 월드에 개체가 남고 도착지에는 복제되지 않아야 한다.
도착 청크에 이미 같은 UUID가 저장돼 있다면 일행은 출발지에 남아야 한다.
음수 좌표에 저장한 포털을 다시 열고, 같은 파일의 다른 청크를 수정해도 포털의 좌표와 저장 시각이 보존되는지 확인한다.
위치 정보가 불완전하거나 다른 지역을 가리키는 슬롯의 저장은 오류를 반환해야 한다. 같은 지역의 정상 청크와 다른 지역의 변경은 저장돼야 한다.
엔드 첫 진입은 Z 좌표가 음수인 쪽까지 발판 25칸과 그 위의 빈 공간을 검사한다.

발밑에 투척용 물병을 던져 두 에디션의 플레이어와 모닥불, 양초의 불이 꺼지는지 확인한다.
플러그인이 잔류 효과의 대상 목록을 받을 때는 먼저 닿은 대상이 줄일 반경도 반영한다.
반경 3인 구름에 중심의 대상부터 검사하면 중심에서 2.8블록 떨어진 다음 대상은 목록에 없어야 한다.
투척용 신속 물약이 바로 위 3블록 높이에 서 있는 플레이어에게 적용되면 실패다.
잔류 물약은 직격한 대상의 발밑을 중심으로 10틱째에 처음 작용한다. 같은 대상은 30틱째에 다시 효과를 받을 수 있다.
플러그인이 첫 적용을 취소하면 다음 검사 시점인 15틱째에 다시 시도한다. 한 명만 제외한 경우 그 사람의 대기 시간이 생기면 안 된다.

신호기와 물약 효과가 겹치면 강한 효과가 끝나는 틱에 약한 효과의 남은 시간을 확인한다.
저장과 재접속을 사이에 두고, 물약을 먼저 마시는 경우와 나중에 마시는 경우를 모두 검사한다.

`/effect give @s saturation 5`는 5틱 동안 매 틱 허기를 1씩 채운다.
2틱 뒤 저장한 경우 다시 불러오면 3틱만 남아야 한다.
`/effect give @s speed 5`는 같은 숫자를 초 단위로 해석하므로 100틱이다.

드래곤 검사는 첫 순찰 경로를 마친 시점의 공격 선택 난수만 고정한다. 착지와 화염구의 실제 빈도는 별도로 기록한다.
비행 중 발사기에서 쏜 화살은 드래곤에 닿아도 체력을 깎지 않는다. 플레이어가 쏜 관통 화살로 같은 경로를 확인한다.
부위별 폭발은 가림이 없는 머리와 꼬리에서 각각 시작한다. 위력 4일 때 체력 감소는 57과 15.25이며 여러 부위의 피해를 합산하지 않는다.
회복에 사용 중인 엔드 수정만 드래곤과 연결된다. 체력이 줄어든 상태에서 10틱마다 1이 회복되고,
수정을 깼을 때 드래곤이 폭발 반경 밖에 있으면 체력이 10 줄어야 한다. 다른 수정을 깨면 이 추가 피해가 없어야 한다.

착지한 드래곤의 입 높이에서 화살을 쏘면 불이 붙고 튕겨야 한다. 날개 위 빈 공간을 통과한 화살은 궤도를 유지해야 한다. 비행 중 관통 화살 한 발은 여러 부위와 겹쳐도 드래곤 한 마리로 계산한다.
근접 공격력이 8일 때 머리·목은 8, 몸통은 3의 피해를 받는다. Bedrock은 본체 ID를 보내므로 두 부위 사이에서 시선을 돌려 각각 공격한다. 부위가 닿지 않는 빈 공간에서는 공격 대기시간도 유지돼야 한다.
단축바에서 빈손과 철퇴를 번갈아 선택해 공격력이 8에서 13으로 올랐다가 8로 돌아오는지 확인한다.
철퇴를 든 상태에서 빈손 정보를 보낸 공격은 강타를 소모하지 않아야 한다. 실제 손에 든 철퇴로 강타하면 낙하 거리가 0으로 바뀌고 치명타 연출 패킷이 드래곤 본체의 ID를 가리켜야 한다.
Bedrock 앱에서 포효가 한 번 들리고 입 앞에서 숨결 입자가 나타나는지 확인한다. 화염구가 날아갈 때와 적중할 때의 소리·입자 위치를 서버 패킷 검사와 따로 기록한다.
시야 밖 드래곤과 신호기는 저장 후 새 서버에서 각각 UUID·체력과 결제한 효과를 확인한다.
구형 엔드 월드는 원본의 복사본에서 드래곤이 한 마리만 남고 이미 깨뜨린 수정이 다시 생기지 않는지 검사한다.
화염구가 있던 청크를 비웠다가 다시 불러오면 비행 방향과 발사자가 유지돼야 한다.
사망 연출 160틱에 저장하면 같은 드래곤이 남은 40틱을 마친 뒤 출구를 열고 알을 하나만 남겨야 한다.
이미 죽은 드래곤의 타이머가 없는 옛 저장 파일은 경험치 중복 지급을 피하도록 마지막 지급분만 준다.
엔드 전투 파일에는 드래곤의 청크 좌표와 부활 의식을 구분하는 `ritual_id`가 들어간다.
부활 도중 지형보다 늦게 불러온 수정의 보호가 의식 종료 후 풀리는지 확인한다.
이전 빌드로 되돌릴 때는 업데이트 전 같은 시점에 백업한 엔드 지형, 엔티티 파일과
`.sculith-dragon-fight.json`을 함께 복원한다.

자연 스폰 수를 세기 전에 `tick freeze` 상태로 약탈자와 돼지를 각각 소환해 처치한다.
처치한 틱부터 `@e`와 `@n`으로 해당 몹이 선택되지 않아야 한다. 같은 위치의 살아 있는 다른 개체와 표식은 계속 선택할 수 있어야 한다.
사망 화면에 있는 플레이어도 `@a`와 자신의 명령 문맥인 `@s`로는 선택할 수 있다.

구조물 검사는 시드 0의 지형과 조명을 생성하고 플레이어 위치와 스폰 난수를 고정한다.
같은 칸의 중복 스폰, 플러그인의 스폰 취소, 월드를 다시 연 후의 스폰을 검사한다.
표본 검사에서는 생존 플레이어 한 명을 두고 원래 가중치로 위치와 몹을 뽑는다.
요새의 블레이즈와 위더 스켈레톤, 전초기지의 약탈자, 바다 신전의 가디언을 확인한다.
시뮬레이션 거리 밖에 있던 적대적 몹은 다시 범위로 들어온 시점부터 한도에 포함된다.
전체 팩에서 두 플레이어의 스폰 영역이 겹칠 때 각자 69마리에서 마지막 한 자리를 검사한다.
둘 중 한 명의 한도가 차면 공통 구역에 추가로 생성하지 않는다.
자연 상태에서 시간당 몇 마리가 나타나는지는 별도로 측정한다.

네더에서 지형을 만들기 전에 `/locate structure minecraft:fortress`를 실행한 경우와 실행하지 않은 경우를 비교한다.
시드 0에서 청크 (-96, 1)은 요새, (-81, 72)는 보루다. 요새 옆 청크의 (-1518, 55, 27)에서 블레이즈와 위더 스켈레톤 후보가 모두 남아야 한다.
가져온 Java 월드는 구조물이 시작하는 청크까지 복사한다. 저장된 경계가 현재 시드와 다를 때 위치를 확인하고 조명 재계산과 재시작 뒤에 반복한다.

`content_pack.py`는 `/forceload`로 유지한 청크에 소·양·돼지를 한 마리씩 남기고 서버를 재시작한다.
다시 강제 로드하거나 플레이어가 접속하기 전에 세 마리가 모두 복원돼야 한다.
소에 지정한 이동 속도 0.375와 양·돼지의 기본값 0.23·0.25를 각각 확인한다.

폭발 검사는 보통 난이도에서 체력 상한을 100으로 올려 기본 체력 20을 넘는 피해까지 기록한다.
두 플레이어를 폭발 중심 양쪽에 같은 거리로 세우고 방어구 없이 받은 피해와 체력 변화를 비교한다.
`floor_blasts_damage_both_survival_players_at_equal_range`에서는 흑요석 바닥 위 (8.5, 100, 8.5)를 기준으로 X만 바꾼다.
크리퍼는 3칸에서 16.75, 엔드 수정은 2칸에서 약 65.17, TNT는 수평 2칸에서 약 37.74가 기준이다.
TNT는 폭발 직전 한 틱을 진행한다. 다른 서버에서 비교할 때는 발과 폭발 중심의 실제 좌표, 난이도와 지형도 함께 기록한다.

자동 검사는 서버 상태와 패킷을 확인한다. 실제 앱에서 신호기 창과 결제 조작,
드래곤 비행과 피격 표시, 폭발 뒤 체력 표시를 별도로 확인한다.

### 유황 동굴 진입 순서

저장소 루트에서 실행한다. 매회 새 월드에 전체 바닐라 팩을 적용하고 Java 26.4.1 테스트 클라이언트로 접속한다.

```bash
python3 -u tests/interop/sulfur_order.py target/release/sculith --repeat 2
```

이 검사는 새로 만든 시험 월드에서만 무작위 틱을 끈다. 청크를 전송하기 전에 유황 가시가 자라면
처음 생성된 지형과 구분할 수 없기 때문이다. 일반 서버의 기본값은 그대로 유지된다.

시드 0에서 청크 (−112, −32)로 직행하거나 동서남북으로 여섯 청크 떨어진 곳을 거쳐 들어간다.
인접한 두 웅덩이 중 어느 쪽이 먼저 만들어지느냐에 따라 물과 유황의 위치가 달라진다.
각 경로의 여덟 좌표는 Paper 26.4.1 빌드 94에서 같은 경로로 처음 받은 블록과 대조한다.
같은 경로를 반복할 때는 25개 청크의 높이 −48부터 31까지 512,000칸을 서로 비교한다.
이 검사는 처음 받은 청크의 블록 종류만 확인한다. 저장 뒤의 유체 변화와 실제 앱의 표시는 별도로 확인한다.

### Paper 지형 대조

시드 0에서 Paper 26.4.1 빌드 93과 같은 지형이 나오는지 비교한다. 다음 명령은 저장소 루트에서 실행한다. `build`에는 Paper를 이미 실행해서 `libraries`와 `versions`가 있는 경로를 지정한다. 빌드에 쓰는 JDK는 Paper와 같은 버전이어야 한다.

```bash
python3 tests/interop/terrain_reference/check.py build "$PAPER_HOME" TerrainReference.jar
```

만든 JAR은 **새 월드만 쓰는 로컬 시험 서버**의 `plugins`에 넣는다. `level-seed=0`, `generate-structures=true`와 기본 세 차원을 사용한다. 다른 플러그인은 넣지 않는다. 이 도구는 청크를 생성하고 동굴 굴착을 끈 네더 월드 하나를 추가한다. 콘솔에 `Terrain reference complete`가 표시되면 서버를 중지하고 결과를 대조한다.

```bash
python3 tests/interop/terrain_reference/check.py check "$PAPER_TEST/plugins/TerrainReference"
cargo test --locked -p sculith-world --lib generation::proto_chunk_test::stage_parity
```

첫 명령은 Paper가 기록한 블록 상태를 공통 번호로 변환하고, 두 번째 명령은 Sculith에서 월드를 생성한다. 두 검사 모두 저장된 단계별 해시와 섹션별 체크섬을 읽는다. 기준 파일은 자동으로 바뀌지 않는다. Paper의 `TERRAIN`은 굴착까지 끝난 단계다. 네더의 표면은 별도 월드에서 먼저 대조한다. 원점 주변처럼 이웃 청크가 먼저 생성된 경우는 생성 순서가 같아야 비교할 수 있다.

오버월드 5곳, 네더 4곳, 엔드 10곳에서 단계별로 총 42개 청크를 대조한다. 엔드에는 공허와 주섬, 흑요석 기둥, 외곽 섬의 후렴초가 포함된다. 각 차원에 장식 전후가 달라지는 청크가 적어도 하나 있어야 한다. 이 검사는 블록 상태만 비교한다. 구조물 저장 정보와 상자 전리품, 엔티티는 별도 검사 대상이다.

### 접속 중인 플레이어에게 `/fill` 보내기

평지 월드의 복사본에서 플레이어가 이미 받은 청크를 고른다. Y=80부터 95까지 한 구역을
돌로 채운 뒤 공기로 비운다. 두 명령이 각각 4,096칸을 바꿔야 한다. 서버 시간을 멈추지 않는다.

| 자동 검사 | 확인하는 내용 |
| --- | --- |
| `java_native.py` | 전체 팩을 켜고 Java 777·778·779에서 각각 기본 레지스트리를 아는 클라이언트와 모르는 클라이언트를 재접속시킨다. 여섯 명 모두 해당 구역에서 서로 다른 4,096개 위치와 버전별 블록 상태를 받아야 한다. |
| `operator_intro.py` | OP 검사가 끝난 임시 서버에서 인트로 플러그인을 빼고 다시 시작한다. Bedrock 2225·2259에서 기본판과 전체 팩을 각각 확인한다. 블록 층과 물 층은 각 4,096칸이며 한 패킷에 층마다 최대 128칸이다. 서버에서도 X·Y·Z 방향으로 인접한 모든 칸과 모서리 한 칸을 대조한다. |

`console_ms`는 명령을 보내고 서버 로그에서 성공을 읽을 때까지 걸린 시간이다.
Java의 `all_clients_ms`는 같은 시점부터 마지막 클라이언트가 갱신을 받을 때까지 잰다.
Bedrock의 `receipt_ms`는 한 클라이언트가 첫 갱신을 받은 때부터 마지막 갱신을 받은 때까지 잰다.
일시 정지한 빈 월드의 측정값과 각각 구분해서 기록한다.

`java_native.py`는 이어서 같은 청크에 4단 신호기를 준비한다. 여섯 플레이어가 빈 결제 칸을 확인한 뒤
한 명이 에메랄드 한 개를 Shift 클릭하고 신속 II를 선택한다. 여섯 명이 340틱짜리 효과를 두 번
받아야 한다. 최초 적용 패킷의 플래그는 15, 갱신 패킷은 7이다. 두 번 모두 확인하면
`JAVA_BEACON_PASS`가 기록된다. 에메랄드 두 개를 한꺼번에 Shift 클릭하면 인벤토리와
단축바 사이에서만 이동한다. 결제하려면 우클릭으로 한 개를 나눠 넣는다.
Bedrock은 전체 팩에서 `operator_intro.py`의 대량 블록 검사 뒤에 같은 높이의 신호기를 연다.
에메랄드 두 개 중 하나를 사용해 성급함과 재생을 선택한다. 창을 닫은 뒤 남은 에메랄드와 두 효과의
갱신을 확인하면 `BEDROCK_BEACON_PASS`가 기록된다.

### 100명 부하 판정

기본 부하 시험은 Bedrock 1.26.71(2259) 75명과 Java 26.4.1(779) 25명이 같은 월드에서 움직인다.
시험 전에 공식 정식판과 빌드 번호를 확인한다. 핫픽스가 프로토콜을 공유하면 로그인에 쓰는 버전 문자열도 확인한다.
이전 버전을 함께 검수할 때는 Actions의 `java_clients`에서 프로토콜 조합을 선택한다.
`MIXED_INPUT.java_protocols`에 요청한 버전이 기록되며, 25명 각각의 버전과 순서가
요청과 다르면 해당 회차를 무효로 처리한다.
로컬에서 `mixed_series.py`와 `bedrock_burst.py`는 기본으로 779를 사용한다.
`--java-protocol 777 778 779`를 쓰면 26.3 9명, 26.4 8명, 26.4.1 8명을 연결한다.
구성이 다른 회차는 구분해서 기록한다. 시야는 16청크,
시뮬레이션 거리는 4청크로 맞춘다. 기존 화살 1,024개에 명령 블록으로
1,024개를 더 만든다. 양쪽의 수신 ID가 일치해야 한다. 기본판, 전체 팩,
기본판과 RPG Wasm 조합의 순서를 바꿔 가며 각각 6회 측정한다. 추가 3회씩은
2,048개가 살아 있는 60초 구간도 별도 기록한다.

* 서버는 틱을 50ms마다 정해진 시각에 시작하며 일찍 시작하지 않는다. 마지막 틱의 시작이
  첫 틱을 기준으로 계산한 시각보다 5ms 이상 늦으면 20 TPS 미달이다. 60초 구간에서는
  0.01%만 계속 느려져도 여기에 걸린다. 이 값이 `schedule_slip_ns`다.
  구간 끝에서 틱 하나가 통째로 빠져도(`whole_ticks_over_budget`이 1 이상) 미달이다.
  `tps`와 `tick_delta_ns`는 첫 틱과 마지막 틱이 끝난 시각으로 계산한다. 마지막 틱이 첫 틱보다
  오래 걸리기만 해도 20에 조금 못 미치므로 참고용으로만 남긴다.
  `9fe5ccb`까지의 기록은 `tick_delta_ns`가 1ns라도 양수면 미달로 셌다. 이 방식에서는 밀리지 않은
  서버도 구간의 약 40%가 탈락했다.
* 연속 100틱을 한 틱씩 옮기며 처리 시간의 95번째 값을 구한다.
  모든 구간에서 이 값이 50ms 이하여야 한다.
* `MIXED_RESULT.passed`는 해당 구간의 TPS와 P95만 나타낸다.
  `MIXED_SUMMARY.passed`는 모든 구간과 개별 부하 검사를 통과해야 참이다.
  화살 생성 틱 등 별도 예산을 초과하면 측정값은 유지하고 회차별 실패 항목을
  `failed_checks`에 기록한다. 정상 측정 중 기준 미달은 종료 코드 2, 측정 실패는 1이다.
* `MIXED_INVALID`는 측정 실패다. 인원 이탈, 화살 불일치, 기록 누락 등을 확인하고
  기존 결과를 보존한다. 평균이나 가장 빠른 회차로 실패를 덮지 않는다.

`MIXED_RESULT`와 `MIXED_INVALID`에서 Bedrock 수신 인원은 두 항목으로 나뉜다.
`terrain_complete`는 처음 시야의 청크 좌표를 전부 받은 인원이고,
`bedrock_complete`는 새로 생성된 화살을 전부 받은 인원이다.
`terrain_positions`는 한 명이 받아야 하는 청크 좌표 수이고
`terrain_max_missing`은 한 명에게서 가장 많이 누락된 좌표 수다.
수신 기록이 없으면 해당 값은 `null`이다. 이 경우 0명으로 집계하지 않는다.

각 Bedrock 관찰자는 지정된 상대 한 명의 스킨 목록과 캐릭터 생성 순서를 확인한다.
`peer_skin_order.wire`는 수신 시점에 같은 UUID의 `PlayerList` 추가가 매번
`AddPlayer`보다 먼저 온 관찰자 수다. 목록에서 빠지면 다시 추가되어야 한다.
한 번이라도 순서가 틀리거나 관측이 누락되면 이후에 정상 생성돼도 통과시키지 않는다.

`decoded`는 테스트 클라이언트의 `ReadPacket` 반환 순서로 센 값이다.
`wire_only`와 `decoded_only`는 각각 한쪽에서만 순서를 지킨 관찰자 수다.
두 경로가 다르면 수신 기록을 기준으로 판정한다. 이 기록으로 실제 게임 화면에서
스킨이 보였는지 알 수 없으며, 기록을 추가하기 전의 실패도 그대로 둔다.
로컬 부하 시험에서는 연결을 맺을 때 양쪽 주소를 한 번만 읽는다. 패킷마다
관찰자가 ICE 후보를 다시 조회하면서 지형과 화살 수신이 밀리는 것을 막기 위해서다.
서버의 전송 방식과 시험의 수신 기준은 동일하다.

`motion_timeline`은 보낸 입력과 일치하는 상대 좌표를 가장 오래 기다린 구간이다.
`unmatched_changes`는 그 사이 입력과 일치하지 않아도 좌표가 달라진 횟수다.
`received_change_gap`은 입력 일치와 관계없이 좌표가 바뀌지 않은 최장 구간이라 관찰자와 상대가 다를 수 있다.
두 구간 모두 `new_arrows`는 새로 받은 화살 수다. 첫 화살과 마지막 화살, 명령 블록이 실행된 틱의
시작과 끝은 모두 이동 시작 시점에서 지난 밀리초로 기록한다. 수신 간격 판정은 기존대로 입력 일치 기준을 쓴다.

원본 JSON의 `arrow_receipts.arrivals`에는 관찰자별 첫·마지막 화살 수신 시각, 최대 공백과
그 직전·직후 화살 ID가 남는다. 같은 호스트에서 전송 경로를 추적할 때는
`bedrock_burst.py`의 `--arrow-wave`와 `--trace-spawn-queue`를 함께 켠다.
실행이 끝나면 `python3 tests/interop/spawn_timing.py trial.json`을 실행한다.
JSON과 같은 폴더에 원본 `trial.server.log`가 있어야 한다. 연결 번호가 16의 배수인 세션에서
엔티티 ID가 8의 배수인 표본만 기록한다. 연결과 화살 ID로 서버 대기 시간을 구하고
`viewer_runtime_id`로 수신 기록을 찾는다. 표본 묶음과 클라이언트가 수신한 전체 화살의
시작·끝은 서로 다를 수 있다. 추가 로깅 비용이 있어 이 실행은 출시 성능 집계에서 제외한다.
`accepted_ns`는 서버가 전송 계층에 맡긴 시각이다. `outstanding_bytes`는 그 직후
SCTP가 확인을 기다리는 바이트 수다. `pending_including_batch_bytes`는 현재 묶음까지
포함한 서버 대기열 크기라 전송량과 더할 수 없다.

같은 위치에 대량 소환한 정지 화살만 대기 중이면 Bedrock 연결마다 첫 전송을
4~19ms 뒤로 분산한다. 이후 묶음은 8ms 간격으로 보낸다. 묶음을 대기열에 넣은 뒤
96ms가 지나면 추가로 기다리지 않는다. 전송 계층과 클라이언트의 처리 시간은 이 상한에 포함되지 않는다.

화살보다 먼저 생성된 다른 엔티티의 일반 이동은 전송을 기다리는 화살 묶음보다 먼저 보낼 수 있다.
플레이어가 몸으로 서로 밀렸을 때 서버가 본인에게 보내는 속도도 이 경로를 쓴다. 화살은 몸으로 플레이어를
밀 수 없다. 서버는 속도를 전송 대기열에 넣을 때 밀림을 구분하고, 보낼 때 수신자와 입력 틱을 확인한다.
첫 위치는 바로 전송한다. 1ms 안에 다음 위치가 들어오면 같은 타이머로 함께 보낼 수 있는 움직임을 모은다.
추가 위치가 도착해도 마감 시각은 연장되지 않는다. 화살 전송 시각이 먼저 오면 모은 위치를 보낸 직후 화살을 보낸다.
같은 형식의 속도 패킷이라도 피격이나 플러그인에서 보낸 것은
기존 순서를 지킨다. 위치 보정, 순간이동, 해당 화살의 이동과 제거가 대기 중이면 화살부터 바로 보낸다.
검수할 때는 화살 1,024개의 도착과 기존 플레이어의 최대 이동 수신 공백을 함께 확인한다.
`motion_timeline.interleaving.with_peer_changes`는 첫 화살과 마지막 화살 사이에
다른 플레이어의 위치 변화를 받은 관찰자 수다. `longest_run`은 그 변화 없이 연속으로
받은 화살 수의 최댓값이다. 두 값은 전송 순서를 진단하는 데 쓴다.

화살 제거 응답이 누락되면 `MIXED_INVALID.cleanup`에서 `hold_counts`와 `logged_kills`를
먼저 대조한다. 전자는 유지 중 태그로 센 화살 수이고 후자는 제거 명령 이후 최종 로그에
남은 처리 건수다. `wait_ms`와 `play_ended`로 응답을 기다리는 중에 시험이 끝났는지 확인한다.
`entities_before`와 `entities_after`는 명령 전후로 완전히 끝난 틱의 월드 전체 엔티티 수다.
명령 전송 시각과 겹친 틱은 제외한다. 종료 후 찾은 응답은 원인 분석에만 사용한다.

[로컬 재현 명령과 원본 틱 기록 검산](../tests/interop/bedrock/README.md#repeat-a-candidate-run)

### Dragonfly와 Bedrock 이동 비교

[비교 시험](../tests/interop/bedrock/README.md#repeat-a-candidate-run)에서 같은 프로토콜의
100명이 평지에서 걷는다. 각 클라이언트가 반경 16의 초기 청크 797곳을 모두 받고
지정된 상대의 이동을 확인해야 한다. 한 명이라도 입력률이나 위치 일치율이 95%에
못 미치면 해당 회차를 무효로 기록한다.

`MOVEMENT_PAIR`의 수치는 Dragonfly 측정값에서 Sculith 측정값을 뺀 시간이다.
양수면 Sculith가 빠르다. 틱 사이에 처리한 걷기 입력 시간은 다음 틱에 합산한다.
Dragonfly 계측은 별도 세션에서 처리한 입력 시간을 포함하지 않는다. 입력부터 상대가
위치를 받기까지의 시간과 수신 간격을 함께 확인한다. 실제 앱 FPS는 따로 측정한다.

`--require-lead`로 실행하면 최소 3회 모두 20 TPS와 50ms 기준을 만족하고,
최악 연속 100틱 처리 P95, 상대 이동 지연 P95, 수신 간격 P95가 매번 더 낮으며
위치 보정 횟수도 더 많지 않아야 통과한다. 동률이나 일부 성공은 우세로 기록하지 않는다.
기본 검수에서는 `MOVEMENT_SERIES`로 이 판정을 별도 표시한다.

### 성능 결과를 읽는 법

* `MIXED_INVALID`에 기록된 인원과 수신 수, 실패 항목부터 확인한다. 해당 시도의
  TPS와 P95는 유효한 회차에 합산하지 않는다.
* `MIXED_RESULT`에서 생성 틱과 명령 실행 시간을 확인한다. 생성 직후에 한 번
  크게 멈춰도 P95가 낮을 수 있다. 가장 긴 틱과 이동 수신 공백을 함께 본다.
* `same_arrow_order`는 추가 화살을 받은 순서까지 모든 클라이언트에서 같은지 나타낸다.
  ID가 중복되거나 누락되지 않았는지와 순서가 같은지를 독립적으로 검사한다.
* `timing.start_delta_ns`는 첫 틱부터 마지막 틱까지 실제 시작 간격의 합과
  50ms 주기로 계산한 합의 차이다. 여기에 마지막 틱과 첫 틱의 처리 시간 차이
  `work_delta_ns`를 더하면 완료 시각 기준의 오차가 된다. 양수면 목표보다 늦다.
  TPS 판정에는 시작 간격의 차이만 쓴다.
  `max_completion_gap_ms`는 연속한 두 월드 틱의 완료 간격 중 가장 큰 값이다.
* `timing.first_body_ns`와 `last_body_ns`는 같은 측정 구간의 첫 틱과 마지막 틱을
  나노초 단위로 나눈 기록이다. `chunk`에는 명령 실행이 포함된다. `other`는 기록된
  단계 밖에서 쓴 시간이다. 틱 시작 전에 처리한 이동은 본문 시간에 더하지 않는다.
* `timing.mean_ms`는 측정 월드의 틱당 평균이다. 준비, 추적 대상 수집, 가시성 판정,
  패킷 준비를 뺀 `remaining`에 청크·플레이어·엔티티 처리 등이 들어간다.
  `command_tick_ms`에는 화살을 생성한 틱의 같은 항목이 기록된다.
  `first_tick_ms`와 `last_tick_ms`에서 같은 단계의 시간을 비교해 어느 단계가
  측정 구간 양 끝의 처리 시간 차이에 기여했는지 확인한다.
* `play`의 `motion_timeline`에는 가장 긴 이동 수신 공백을 기록한다.
  `boundary`가 `play_start`면 첫 이동까지 걸린 시간이다. `between_updates`면
  수신 공백과 해당 입력의 간격(`matched_input_spacing_ms`)을 비교한다.
  종료 시각(`end_after_play_start_ms`)에서 공백 길이(`duration_ms`)를 뺀 값이 시작 시각이다.
  화살 생성 틱(`command_start_ms`부터 `command_end_ms`까지)과 겹치는지 확인한다.
* `_play`로 끝나는 CPU와 이동 수신 값은 전체 이동 구간 기준이다.
  서버·Bedrock 클라이언트·Java 수신 스레드의 평균 사용 코어 수와 호스트
  한도를 대조한다. 테스트 클라이언트의 수신 간격과 실제 화면 FPS는 별도로 기록한다.
* 구동기 비교에는 Bedrock 1.26.71(2259)로 100명이 접속한다. Dragonfly 빌드의
  커밋과 클라이언트 버전을 함께 남긴다. 2225 결과는 이전 버전 기록으로 분리한다. 시야 16,
  시뮬레이션 거리 6에서 66초간 이동한다. 틱과 CPU는 가운데 60초, 다른 플레이어의
  이동 전달 지연과 수신 간격, 보정 횟수는 66초 전체를 집계한다. 보정 횟수는
  `CorrectPlayerMovePrediction` 패킷만 센다. 플러그인과 화살을 추가한 혼합 부하와 구분한다.
* 판정용 틱 시간에는 Sculith만 틱 사이에 처리한 이동 비용을 다음 틱에 합산한다.
  양쪽 모두 월드 틱 본체만으로 최악의 연속 100틱 P95를 따로 계산한다.
  `MOVEMENT_RESULT`의 `body_worst_100_p95_ms`는 통과·우위 판정에 쓰지 않는다.

## 이동과 회로

공중 체류 시간은 서버 시뮬레이션 틱으로 센다. 두 에디션에서 걷기, 점프와 착지,
활강, 탑승, 부유 효과, 플러그인이 허용한 비행 중에 접속이 유지되는지 확인한다.
순간 이동 직후와 지형이 로드되는 중에 시간이 누적되지 않아야 한다.
`allow-flight=true`로 재시작하면 체류 시간 제한만 풀리고 비행 권한은 바뀌지 않아야 한다.

회로는 복사한 월드에서 틱을 멈추고 입력을 준 뒤 게임 틱 단위로 진행한다.
다음 항목을 세 번씩 관측하고 각 회차의 전환 시점을 기록한다.

| 회로 | 확인할 값 |
| --- | --- |
| 청크 경계의 중계기 40개 | 1단에서 1틱 후 꺼짐, 2틱 후 전부 켜짐. 입력을 제거해도 같은 지연 적용 |
| 중계기에 1틱만 전원 공급 | 1~4단 각각 2·4·6·8틱에 켜지고 4·8·12·16틱에 꺼짐 |
| 관측기와 비교기 | 관측기는 2틱에 켜지고 4틱에 꺼짐. 비교기는 두 방향 모두 2틱 후 갱신 |
| 횃불과 램프 | 바닥·벽 횃불은 2틱 뒤 전환. 램프는 즉시 켜지고 전원 제거 4틱 뒤 꺼짐 |
| 공급기·발사기·자동 제작기 | 4틱에 입력 아이템 소비. 전원을 제거할 때 추가 소비 없음 |
| 자동 제작기와 통 | 케이크 재료를 넣고 전원을 켠 순간을 0틱으로 기록. 3틱까지 재료가 남고 4틱에 케이크 1개와 빈 양동이 3개가 통으로 이동. 즉시 재료를 채워도 전원이 켜진 동안 추가 소비 없음. 전원을 껐다 다시 켜면 같은 지연과 수량 확인 |
| 수평 호퍼 2개와 상자 40줄 | 설치 순서를 바꾸어도 각 상자에 8틱마다 하나씩 도착. 96틱에 12개, 128틱에도 12개 |

## Windows ZIP과 기존 월드

Windows 패키지 검사는 v0.2.5, v0.2.6, v0.2.7, v0.2.8의 공개 ZIP을 각각 받는다. 압축을 풀기 전에 버전별 SHA-256을 대조한다.
이전 버전에서 금 블록을 놓고 저장한 뒤 서버를 종료하고 폴더를 복사한다. 후보 ZIP으로
업데이트할 때 월드·설정·플러그인 파일이 유지되고 이전 실행 파일이 백업되어야 한다.
후보가 금 블록을 읽고 다이아몬드 블록으로 바꾼 뒤 재시작해도 변경이 남아야 한다.
마지막으로 이전 실행 파일과 중지 시점의 월드 복사본을 함께 복구해 금 블록을 확인한다.
각 버전에서 준비, 업데이트, 재시작, 백업 복원 순으로 `WINDOWS_WORLD` 네 줄과 최종 통과 기록을 확인한다.

업데이트 거부, 잘못된 체크섬 차단, 새 프로세스 시작 실패 시 자동 복원은
`tools/windows/test-update-check.ps1`에서 별도로 검사한다. 시작 실패는 시험용으로 발생시킨다.

## 실제 게임 앱

테스트 클라이언트는 화면을 그리지 않는다. 아래 항목은 실제 앱에서 직접 확인한
경우에만 통과로 기록한다. 계정 이름, 식별자와 접속 주소는 공유 전 가린다.

1. **Bedrock OP**. 새 플레이어가 들어온 뒤 콘솔에서 `op @a`를 실행한다.
   연결 유지, 자동완성, `/gamemode creative` 동작을 확인한다.
   재접속과 서버 재시작 후에도 권한을 확인하고 마지막에 해제한다.
2. **첫 접속 폼**. 인트로 플러그인을 설치하고 새 플레이어로 접속한다.
   다음·이전·닫기를 누른 뒤 다시 접속한다. 자동으로 다시 뜨지 않고
   `/sculithintro`로 열리는지 확인한다.
3. **공통 리소스팩**. [공통 팩](resources.ko.md)에서 암호화를 켜고 두 앱의 캐시를 비운다.
   같은 위치의 텍스처·모델·소리를 확인하고 재접속 후에도 비교한다.
   Java에서는 기본 앱과 Companion 설치 결과를 구분한다. 걷기 동작에
   `q.is_moving && !(q.is_sprinting || q.is_swimming)`을 지정한다. Companion에서 걸을 때 동작이
   재생되고 질주하거나 수영하면 멈추는지 확인한다. 다른 텍스처를 넣은
   `java_pack`을 지정하고 재시작한다. Java만 바뀌는지 확인한 뒤 설정을 지우고 다시 시작해
   자동 변환으로 돌아가는지 확인한다.
4. **청크와 프레임**. 같은 기기에서 해상도, 시야 거리, 프레임 제한을 고정한다.
   정지, 장거리 비행, 방향 전환, 화살 생성과 유지 구간을 나눠 화면 공백과 끊긴 시각,
   평균 FPS와 프레임 시간 P95를 기록한다. 서버의 `/tps true` 표시와 구분한다.
5. **계정 연결**. [프로필 연결 절차](player-links.md)를 거친 계정으로 한 번에
   한 에디션씩 접속한다. 월드, 좌표, 인벤토리, 경험치를 양방향으로 확인한다.
6. **블록 갱신**. 두 앱으로 같은 평지 월드에 접속한다. 음수 좌표의 구역 경계를 걸쳐 돌과 공기를
   번갈아 채운다. 물이 찬 반 블록과 상자도 놓고 두 화면의 상태를 재접속 전후에 비교한다.
7. **물약 사용**. 생존 모드에서 같은 물약 두 병을 나란한 슬롯에 둔다. 다 마시기 직전에 슬롯을
   바꿨다가 돌아오면 두 병이 남고 효과가 없어야 한다. 다시 끝까지 마시면 한 병만 빈 병으로 바뀌어야 한다.

각 항목에는 커밋, 앱 버전, 기기·그래픽 설정, 팩과 플러그인, 시각, 근거 파일을 남긴다.
미검증 항목이나 재현되는 데이터 손실·접속 종료가 있으면 출시 판단에 명시한다.

### 느린 틱 추적

같은 서버에서 한 번에 한 항목만 바꾸고 동일한 봇 경로와 월드 복사본으로 재실행한다.
서버를 시작하기 전에 [틱 프로파일](compatibility.md)에 쓰는 환경 변수를 설정한다.

```sh
export SCULITH_BENCH_TICK_PHASES=1
export SCULITH_BENCH_TICK_PHASES_OUTPUT=ticks.tsv
export SCULITH_BENCH_PLAYER_PHASES_OUTPUT=players.tsv
export SCULITH_BENCH_PRELUDE_PHASES_OUTPUT=prelude.tsv
export RUST_LOG=info,sculith::benchmark=trace
```

서버 콘솔 출력을 `server.log`로 저장하고 서버를 정상 종료한다.
`WORLD`에는 측정 월드 UUID, `START_NS`에는 부하 측정 시작 시각을 유닉스 나노초로 넣는다.

```sh
python3 tests/interop/tick_costs.py --ticks ticks.tsv --log server.log \
  --player-phases players.tsv --prelude-phases prelude.tsv \
  --world "$WORLD" --start-ns "$START_NS" --seconds 60 --players 100 \
  --csv phase-costs.csv
```

`metrics`의 최악 연속 100틱을 `worst_window`에서 구간별로 분해한다. `above_50_ms`는
50ms를 초과한 틱만 모은 값이다. 각 단계에서 경과한 시간에는 대기 시간도 포함된다.
에디션별 입력과 청크 경계 통과 시간은 `packet_input` 안에서 측정한 값이므로
`nested_packet_input`을 더하면 중복된다. 구간별 P95의 합으로 전체 P95를 계산할 수 없다.
프로파일이 누락되거나 다른 회차와 섞이면 해당 분석을 중단한다.

### 화살 생성과 삭제

`mixed_series.py --profile`은 채점 후 기본 구성으로 진단 회차를 한 번 더 실행한다.
`MIXED_PROFILE`에서 다음 값을 확인한다. 단위는 ms다.

- `arrow_groups.phases_ms`는 같은 월드와 소환 틱에서 묶음으로 처리한 화살의 생성·예약, 추적 등록,
  패킷 준비, 전송 대기열 등록, 월드 등록 시간을 합산한다. 전송 시간에는 클라이언트 수신 대기가 들어가지 않는다.
  `actors`는 묶음으로 처리한 개수다. 나머지 명령 처리 비용은 `remaining_dispatch_ms`에 포함된다.
- `cleanup_ms`는 콘솔 명령을 꺼낸 뒤의 월드 대기, 대상 선택, 제거, 나머지 명령 처리를 나눠 기록한다.
  명령 입력부터 응답까지 걸린 시간이나 두 틱 사이의 간격과는 측정 범위가 다르다.
- `removal_ms`는 `cleanup_ms.remove`의 세부 내역이다. 등록된 엔티티 검색(`lookup`),
  제거 확정과 태그 정리(`claim`), 탑승 관계와 스폰 수 정리(`links`), 추적 해제와 에디션별 전송
  (`tracker_other`, `java`, `bedrock`), 월드 목록 반영(`registry`), 남은 시간(`other`)을 구분한다.
  이전 형식의 로그는 따로 측정하지 않은 앞 세 구간을 `other`에 포함한다.

기록이 없는 항목은 `null`로 표시한다. 0ms로 해석하지 않는다. 진단 회차는 TPS와 P95 합격 횟수에서 제외한다.
