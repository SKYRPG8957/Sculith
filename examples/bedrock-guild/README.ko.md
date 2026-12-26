# 스컬리스 길드 의뢰

게임에서 `/guild`를 입력하면 산등성이 정찰 의뢰가 열립니다. 의뢰 수락은 캐릭터에 한 번 저장되고 내 의뢰에서 다시 볼 수 있습니다. 닫기 또는 Esc로 돌아갑니다.

## 베드락 원본

화면은 `bedrock/ui/server_form.json`에 정의되어 있습니다. 제목이 `길드 의뢰`인 액션 폼이 `server_form_factory`의 `long_form`을 통해 `guild_panel`을 엽니다. 배경, 제목, 지도, 설명은 네 개의 이미지 컨트롤입니다. `form_buttons` 컬렉션은 버튼 셋을 가로로 배치합니다. 기본, 포커스, 누름 그림과 텍스트 바인딩이 이 파일에 있습니다. 버튼 입력은 베드락의 `button.form_button_click`으로 돌아갑니다.

## 자바 바닐라 26.3

플레이어는 서버 리소스팩을 수락하고 `/guild`를 입력합니다. 지도와 한글 버튼을 클릭하면 두 에디션에서 같은 길드 플러그인이 의뢰를 처리합니다.

빌드할 때 베드락 JSON에서 패널 크기, 이미지 위치, 버튼 영역을 읽어 자바 비트맵 글꼴과 대화창을 만듭니다. 서버가 팩을 한 번 전송하고 메뉴를 열 때 대화창을 보냅니다. 자바 기본 클라이언트는 화면 위에 서버 대화창 안내 아이콘을 표시합니다. 베드락의 포커스·누름 그림 전환은 바닐라 자바에서 정지 이미지로 표시됩니다.

## 원본에서 빌드

Python과 Pillow를 준비하고 `examples/bedrock-guild/`에서 실행합니다.

```sh
rustup target add wasm32-wasip2
python build-packs.py --vanilla dist
cp dist/guild-dialog.json plugin/src/dialog-template.json
cargo build --manifest-path plugin/Cargo.toml --locked --release --target wasm32-wasip2
```

PowerShell에서는 `cp` 줄에 `Copy-Item dist/guild-dialog.json plugin/src/dialog-template.json`을 사용합니다. 플러그인을 빌드할 때 대화창을 포함하므로 팩을 먼저 만듭니다.

## 서버에 적용

서버를 종료하고 기존 플러그인과 팩, `server.properties`를 백업합니다. 다음 세 항목을 함께 복사하세요.

| 빌드 결과 | 서버 폴더 기준 경로 |
| --- | --- |
| `dist/shared/bedrock/` | `resource_packs/guild/bedrock/` |
| `dist/shared/mapping.json` | `resource_packs/guild/mapping.json` |
| `plugin/target/wasm32-wasip2/release/sculith_guild.wasm` | `plugins/sculith-guild.wasm` |

`CARGO_TARGET_DIR`을 설정했다면 표의 `plugin/target`을 해당 경로로 바꿉니다. Java 글꼴 매핑은 빌드할 때 생성되므로 `dist/shared/mapping.json`을 사용하세요.

서버 폴더의 `server.properties`에 다음 값을 설정합니다. 이미 있는 키는 값을 수정합니다. 에디션별 수동 팩 설정은 기본값으로 둡니다.

```properties
java-enabled=true
engine.resource_pack.shared.source="resource_packs/guild/bedrock"
engine.resource_pack.shared.mapping="resource_packs/guild/mapping.json"
engine.resource_pack.shared.required=true
```

서명 없는 예제가 차단되면 격리한 테스트 서버에서만 `engine.plugins.overrides.sculith-guild.allow_unsigned=true`를 사용하세요. Windows PowerShell에서 `.\sculith.exe --check`, Linux에서 `./sculith --check`로 설정을 검사합니다. 서버를 시작하고 콘솔에서 `plugin list`로 `sculith-guild`가 로드됐는지 확인하세요. 두 에디션에서 각각 팩을 수락한 후 `/guild`를 실행합니다. 명령 권한 `sculith-guild:guild`는 기본적으로 모든 플레이어에게 허용됩니다.

팩을 바꿀 때는 베드락 manifest의 헤더와 모듈 버전을 올리고 팩과 플러그인을 함께 교체합니다. 기존 Sculith Companion용 폼을 유지하는 서버는 `--features companion`으로 플러그인을 빌드하고 기존 팩 매핑을 사용합니다.

기준 자료는 Mojang의 정식 샘플과 Bedrock Wiki의 서버 폼 문서입니다. [Mojang 샘플](https://github.com/Mojang/bedrock-samples/releases/tag/v1.26.60.5) · [서버 폼 제작](https://wiki.bedrock.dev/json-ui/modifying-server-forms.html)
