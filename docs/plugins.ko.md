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

새 명령어가 필요하면 `examples` 안에서 프로젝트를 복사한 뒤 패키지명, 명령어, 권한, 데이터 네임스페이스를 함께 변경하세요. [시작 폼](../examples/bedrock-intro/plugin/src/lib.rs)은 접속 처리와 `/sculithintro`를, [길드 예제](../examples/bedrock-guild/README.ko.md)는 두 에디션의 리소스팩 연결을 보여 줍니다.

소개 폼의 글꼴과 이미지는 플러그인에 들어 있지 않습니다. 예제를 내 서버에 맞게 바꿀 때는 [공통 리소스팩](resources.ko.md)에 필요한 텍스처와 글꼴을 넣고 [글꼴 매핑](resources.md#explicit-mappings)의 `bitmap_fonts` 설정과 플러그인의 글꼴 이름을 맞추세요.

## 네이티브 플러그인 업데이트

서버를 교체할 때 같은 커밋과 Rust 도구 체인으로 네이티브 플러그인을 다시 빌드하세요. 서버의 [`PLUGIN_API_VERSION`](../crates/sculith-core/src/plugin/mod.rs)과 플러그인의 `SCULITH_API_VERSION`이 다르면 로더가 실행을 거부합니다. 숫자만 바꾸면 메모리 레이아웃이 달라 서버가 종료될 수 있습니다.

ABI 69부터 `BonemealArgs`에 행동 주체인 `player`가 들어갑니다. 디스펜서나 자연 성장에는 플레이어가 없습니다. 직접 `BlockBehaviour`를 구현했다면 `perform_bonemeal`에서 뼛가루를 소비할 때만 `true`를 반환하세요. 보호된 칸이나 취소된 작업은 `false`입니다. 이 변경은 Wasm 플러그인에 영향을 주지 않습니다.

## 로딩 문제가 있을 때

- `--list-permissions`는 서버 내장 권한만 출력합니다. 플러그인 권한은 플러그인이 로드될 때 등록됩니다. [역할 설정](roles.md#한국어)을 확인하세요.
- 서명 없는 플러그인을 차단한 서버에서는 직접 빌드한 예제도 건너뛸 수 있습니다. 격리된 테스트 서버에서만 `server.properties`에 `engine.plugins.overrides.sculith-rpg.allow_unsigned=true`를 넣고 `--check`로 확인하세요.
- 위 명령으로 만든 Wasm 파일 한 개만 설치합니다. 동일한 모듈을 이름만 바꿔 두 번 설치하면 등록이 충돌할 수 있습니다.
- `sculith-plugin-api`의 `register_plugin!`은 Wasm 진입점을 내보냅니다. 네이티브 플러그인은 [로더](../crates/sculith-core/src/plugin/loader/native.rs)가 확인하는 `SCULITH_API_VERSION`, `METADATA`, `plugin`을 내보냅니다. 네이티브 코드는 서버 프로세스의 권한으로 실행되므로 출처를 확인하세요. [연결 테스트 코드](../tests/interop/connections/src/lib.rs)는 인벤토리와 이벤트를 의도적으로 변경하므로 격리된 테스트에서만 씁니다.
- 네이티브 플러그인 파일을 교체할 때는 먼저 서버를 종료하세요. `plugin unload`를 실행해도 라이브러리가 메모리에 남을 수 있습니다. 이 경우 `plugin load`로 다시 불러와도 이전 코드가 실행되고, 파일을 덮어쓰면 서버가 비정상 종료될 수 있습니다.

문제가 생기면 서버를 종료하고 새로 넣은 파일을 치운 뒤 이전 플러그인과 백업을 복구합니다. 삭제한 플러그인이 이미 저장한 데이터는 월드에 남을 수 있습니다. [월드 백업 및 복원](world-snapshot.md)을 참고하세요.
