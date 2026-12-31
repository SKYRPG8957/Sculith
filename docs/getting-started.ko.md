# Windows에서 첫 Sculith 서버 열기

[English](getting-started.md) · [호환성 표](compatibility.md) · [기존 서버 업데이트와 복구](#기존-서버-업데이트와-복구)

이 안내는 현재 소스를 기준으로 합니다. Windows ZIP을 받기 전에 [릴리스 안내](https://github.com/SKYRPG8957/Sculith/releases/latest)에서 사용하는 게임 버전을 지원하는지 확인하세요. Bedrock의 LevelDB 월드나 `.mcworld`는 먼저 [새 폴더로 변환](worlds.md#importing-bedrock-worlds)하세요.

| 에디션 | 게임 버전(프로토콜) | 기본 포트 |
| --- | --- | --- |
| Bedrock | 1.26.71·1.26.70(2259), 1.26.63(2225) | 19132 TCP·UDP |
| Java | 26.4.1(779), 26.4(778), 26.3(777) | 25565 TCP |

같은 에디션이면 게임 버전이 달라도 같은 포트로 접속합니다. 위 Java 버전은 모드나 프록시 없이 바로 접속할 수 있습니다. 이전 서버를 사용한다면 [Java 버전별 접속 방법](java-version-compatibility.md)을 확인하세요.

## 1. 배포 파일 받기

1. [Windows 배포 페이지](https://github.com/SKYRPG8957/Sculith/releases/latest)에서 **Assets**를 펼칩니다.
2. `sculith-windows-x64-*.zip`과 이름이 같은 `.zip.sha256` 파일을 받습니다. 별도로 보이는 **Source code**는 직접 빌드할 때 쓰는 소스 코드입니다. 이 가이드에서는 Windows 패키지를 사용합니다.
3. ZIP을 내려받은 폴더에서 PowerShell을 열고 SHA-256 해시를 확인합니다. 출력된 전체 해시를 `.sha256` 파일 내용과 비교합니다.

   ```powershell
   Get-FileHash -Algorithm SHA256 -Path 'sculith-windows-x64-*.zip'
   ```

4. 해시가 일치하면 ZIP 전체를 쓰기 가능한 빈 폴더에 풉니다. Rust 설치는 필요 없습니다.

## 2. 접속할 에디션 설정하기

**Bedrock만 사용하려면** `sculith.exe`를 두 번 클릭하세요. 처음 실행하면 `server.properties`와 기본 월드 `world`가 생깁니다. [서버 시작 확인](#서버-시작-확인)으로 넘어가세요.

**Java도 사용하려면** 서버가 실행 중일 때 콘솔에 `stop`을 입력하고 종료를 기다리세요. 파일 탐색기에서 `sculith.exe`가 있는 폴더를 열고 주소창에 `powershell`을 입력한 뒤 Enter를 누르세요. 아직 설정 파일이 없으면 첫 줄로 만들고, 이미 있으면 둘째 줄만 실행하세요.

```powershell
.\sculith.exe --init-server-properties
notepad .\server.properties
```

기본값인 `java-enabled=false`를 다음과 같이 바꿉니다.

```properties
java-enabled=true
```

기본 인증 설정을 유지한 채 저장하고 같은 폴더에서 설정을 확인하세요.

```powershell
.\sculith.exe --check
```

교차 플레이를 하려면 `Bedrock enabled=true`와 `Java enabled=true`가 모두 보여야 합니다. 오류가 없으면 `.\sculith.exe`를 실행하세요.

### 비행 판정

기본값은 `allow-flight=false`입니다. 생존·모험 모드에서 지지대 없이 공중에 계속 머무르면 보통 중력에서 80틱이 지난 뒤 연결을 종료합니다. Java와 Bedrock에 같은 기준을 적용합니다. 활강, 탑승, 부유 효과, 플러그인이 허용한 비행은 제외합니다.

플러그인이 비행을 직접 관리한다면 `server.properties`에 `allow-flight=true`를 설정하고 서버를 재시작하세요. 공중 체류 시간 제한만 해제됩니다. 플레이어에게 비행 능력을 주려면 게임 모드나 플러그인에서 별도로 설정하세요.

### 서버 시작 확인

업데이트 질문이 나오면 Enter로 현재 버전을 사용하거나 [업데이트 절차](#기존-서버-업데이트와-복구)를 따르세요. `Server is now running`이 표시되면 콘솔을 열어 두세요.

Bedrock을 켜면 서버는 TCP 연결과 UDP 전송을 모두 준비한 뒤 시작합니다. Windows에서 오류 10013 또는 10048이 나오면 다른 서버가 같은 포트를 쓰는지, Windows가 해당 포트를 예약했는지 TCP와 UDP 각각 확인하세요. 기본 구성에서는 두 프로토콜 모두 사용할 수 있는 번호를 `server-port`에 지정합니다. `server-udp-ports`를 설정했다면 UDP는 매핑의 **내부 포트**를 확인하세요. Java만 열려면 `java-enabled=true`와 `bedrock-enabled=false`를 함께 설정하세요.

## 3. 게임에서 접속하기

첫 교차 플레이 테스트는 서버 PC와 다른 기기를 **같은 로컬 네트워크**에 연결해서 진행하세요. Windows에서 `ipconfig`를 실행하면 사용 중인 네트워크 어댑터의 IPv4 주소를 볼 수 있습니다.

| 접속할 클라이언트 | 입력할 주소 |
| --- | --- |
| 서버와 같은 PC의 Java | 멀티플레이 → 직접 연결 → `127.0.0.1:25565` |
| 다른 기기의 Java | 서버 PC의 로컬 IPv4 주소 뒤에 `:25565`를 붙임 |
| 서버 추가가 가능한 다른 기기의 Bedrock | 주소는 서버 PC의 로컬 IPv4, 포트는 `19132` |

예를 들어 서버 PC가 `192.168.1.20`이면 다른 Java 클라이언트에서는 `192.168.1.20:25565`로 접속합니다. Bedrock에서는 주소에 `192.168.1.20`, 포트에 `19132`를 입력합니다. 예시 주소를 자신의 서버 PC 주소로 바꾸세요. 설정에서 포트를 변경했다면 변경한 값을 사용합니다.

서버에 표시되는 `0.0.0.0`은 연결을 받는 주소를 뜻하므로 게임의 서버 주소로 입력하지 않습니다. 방화벽 확인 창이 나오면 테스트에 사용하는 로컬 네트워크에서 서버 연결을 허용하세요. Bedrock은 기본적으로 같은 포트의 **TCP와 UDP**, Java는 **TCP**를 사용합니다. 인터넷 공개 서버는 로컬 접속을 확인한 뒤 별도로 네트워크 설정을 진행하는 단계입니다.

다른 기기와 접속할 때는 일반 실행을 사용하세요. `--offline`은 같은 PC에서만 쓰는 테스트 모드로, 주소를 루프백으로 제한하고 인증과 LAN 검색을 끕니다. 꺼진 Java 접속을 자동으로 켜주지도 않습니다.

같은 Microsoft 계정도 에디션에 따라 저장 기록이 다를 수 있습니다. 두 에디션에서 좌표와 인벤토리를 이어 쓰려면 [플레이어 저장 연동](player-links.md#한국어)을 확인하세요.

### 공유기 뒤에서 Bedrock 도메인으로 접속하기

공인 IP로는 접속되는데 도메인으로는 월드에 들어가지 못한다면 서버가 게임에 알려 주는 UDP 주소를 확인하세요. Bedrock은 TCP로 접속을 시작한 뒤 UDP로 게임 데이터를 주고받습니다. 공유기 뒤에서 사설 주소를 알려 주면 외부 플레이어가 이 단계에서 멈출 수 있습니다.

외부 주소가 `play.example.org:29132`이고 서버 PC가 `19132`를 쓰는 경우입니다.

1. 도메인의 A 레코드를 공유기의 공인 IPv4 하나로 지정합니다. 일반 웹 프록시는 끄세요.
2. 공유기와 방화벽에서 외부 **TCP와 UDP 29132**를 서버 PC의 **TCP와 UDP 19132**로 전달합니다.
3. `server.properties`를 아래처럼 설정하고 서버를 다시 시작합니다. 도메인은 실제 주소로 바꾸세요.

```properties
server-port=19132
server-public-ip=play.example.org
server-udp-ports=29132:19132
```

게임에는 주소 `play.example.org`와 포트 `29132`를 입력합니다. 외부와 내부 포트가 같으면 `server-udp-ports` 줄을 생략하세요. `server-ip`에는 서버 PC가 직접 사용하는 로컬 주소 또는 `0.0.0.0`을 둡니다.

- `server-public-ip`에는 공인 IPv4를 넣습니다. 스컬리스에서는 도메인도 쓸 수 있습니다. 서버에서 도메인이 내부 IP로 조회된다면 공인 IPv4를 직접 넣으세요. 기존 `engine.networking.bedrock.nethernet.external_ip`와 함께 설정할 수 없습니다.
- `server-udp-ports`는 `포트` 또는 `외부포트:내부포트` 하나를 받습니다. 포트 범위는 지원하지 않습니다. BDS 1.26.63의 `주소:외부포트:내부포트`를 그대로 쓴다면 `server-public-ip`는 비워 두세요.
- 서버는 설정한 도메인의 IPv4를 60초마다 다시 확인합니다. IPv4가 없거나 여러 개면 새 직접 접속을 보류하고 15초마다 재시도합니다. 이미 연결된 세션은 유지합니다.
- `--check`로 설정값을 확인한 뒤 외부 네트워크에서 테스트하세요. 공유기 안에서만 실패한다면 공유기의 NAT 루프백 지원 여부를 확인하세요.

### Bedrock 접속이 끊길 때

서버를 중지하고 `server.properties`에 `nethernet-diagnostics=true`를 넣은 뒤 다시 시작하세요.
문제를 한 번 재현하고 서버 폴더의 `logs/nethernet.log`를 확인하세요. 같은 `session` 번호가 한 번의 접속입니다.
`ms`는 진단을 시작한 뒤 지난 시간입니다.

| 마지막 기록 | 확인할 내용 |
| --- | --- |
| 새 `offer` 없음 | 도메인의 A 레코드와 TCP 포트 전달을 확인하세요. 서버 목록만 새로 고치면 접속 기록이 생기지 않습니다. |
| `public_dns_unavailable` | 서버 PC에서 `server-public-ip`가 IPv4 하나로 조회되는지 확인하세요. |
| `answer_ready` 뒤 ICE 연결 실패 | 외부 UDP 포트와 방화벽, 공유기 전달 설정을 확인하세요. |
| `channel_open kind=Reliable` | 신뢰 채널 하나로 입장할 수 있습니다. `accepted`와 첫 `network_settings`를 확인하세요. |
| `login_accepted` 또는 `player_registered` | 첫 지형 전송이 진행되면 서버가 입장 패킷을 대기열에 넣고 `spawn_queued`를 기록합니다. 이 기록이 늦으면 청크 준비 시간과 전송 대기량을 확인하세요. |
| `spawn_queued` | 클라이언트가 월드 로딩을 확인하면 `client_initialized`가 찍힙니다. 그 전에 `timeout reason=idle`이 나오면 같은 세션의 경과 시간과 게임 버전을 확인하세요. |

`timeout reason=idle`에는 마지막 수신 후 지난 시간(`idle_ms`)과 송신 대기량(`queued_bytes`)이 기록됩니다.
첫 스폰 전에는 송신 대기열에 넣은 청크 수(`ready_columns`)가 5개에 도달했는지 확인하세요.
`pending_columns`는 송신 대기열에 넣기 위해 처리 중인 청크 수입니다. `terrain=unavailable`이면
종료 시점에 지형 상태를 읽을 수 없었습니다.

진단 파일은 IP, 도메인, 사용자 이름, 인증 정보, 패킷 본문을 기록하지 않습니다.
문제를 공유할 때는 해당 세션의 줄만 전달하세요. 일반 서버 로그와 `nethernet-key.der`는 제외하세요.
진단 파일은 재시작하거나 4 MiB에 도달하면 `logs/nethernet.previous.log`로 교체되며 직전 파일 하나를 보관합니다.
`dropped`는 기록하지 못한 줄 수입니다. 검사가 끝나면 설정을 `false`로 되돌리고 다시 시작하세요.

## 4. 5분 정도 함께 확인해 보기

서버 콘솔에서 `tps`로 현재 월드의 TPS와 서버의 틱 처리 시간(MSPT)을 확인하세요. 기본 설정에서는 OP 2단계 이상이거나 [TPS 권한을 받은 플레이어](roles.md#한국어)가 게임 안에서 `/tps true`로 표시를 켜고 `/tps false`로 끌 수 있습니다. 화면이 끊기면 게임에서 측정한 FPS도 함께 기록해 주세요.

1. 서로 만나서 상대의 이동이 양쪽 화면에 보이는지 확인합니다.
2. 새 설정은 스폰 주변을 보호하므로 초기 스폰에서 16블록보다 멀리 이동합니다. 흙 블록을 캐고 다시 놓은 결과가 다른 에디션에도 보이는지 확인합니다.
3. 아이템을 얻고 게임에서 나갔다 다시 들어와 해당 플레이어의 위치와 인벤토리를 확인합니다.
4. **서버 콘솔**에 `stop`을 입력하고 종료될 때까지 기다립니다. `.\sculith.exe`를 다시 실행해 월드와 각 플레이어의 상태가 저장됐는지 확인합니다.

이 과정은 직접 확인한 동작을 알려주기 위한 첫 테스트입니다. 전체 바닐라 기능이나 운영 안정성을 검증하는 테스트는 아닙니다.

## 5. 결과 알려주기

[첫 실행 결과 보내기](https://github.com/SKYRPG8957/Sculith/issues/new?template=first_run.yml)에 설치 성공 여부와 막힌 단계를 남겨 주세요. 한국어와 영어로 작성할 수 있습니다.

정확한 서버 리비전은 다음 명령으로 확인합니다.

```powershell
.\sculith.exe --build-revision
```

게임 클라이언트 버전, Windows 버전, 관련 콘솔 출력, 새 월드와 플러그인 없는 상태에서 테스트했는지도 함께 적어 주세요. 재현 가능한 게임 버그는 [버그 제보 양식](https://github.com/SKYRPG8957/Sculith/issues/new?template=bug_report.yml)을 사용하면 됩니다.

| 막힌 상황 | 먼저 확인할 것 |
| --- | --- |
| 실행 창이 바로 닫힘 | 압축을 푼 폴더의 PowerShell에서 실행해 오류를 확인합니다. `--check`의 출력도 남깁니다. |
| Java 접속 실패 | `java-enabled=true`, Java 버전, 주소와 포트를 확인합니다. 설정 변경 후에는 재시작합니다. |
| 다른 기기에서 접속 실패 | 실제 서버 PC의 로컬 IPv4, 일반 실행 여부, 같은 네트워크, 해당 방화벽 규칙을 확인합니다. |
| 스폰 근처 블록을 바꿀 수 없음 | 기본 스폰 보호 반경인 16블록 바깥으로 이동해 다시 테스트합니다. |
| 클라이언트 버전 오류 | 게임의 정확한 버전을 [호환성 가이드](compatibility.md)와 비교합니다. |

## 기존 서버 업데이트와 복구

콘솔에 `stop`을 입력하고 종료를 기다리세요. 서버 폴더 전체와 폴더 밖에 둔 월드·플러그인 데이터도 백업하세요. 복사본에서 먼저 시험하고 외부 경로도 복사본을 가리키는지 확인하세요.

- **시작할 때 업데이트**하려면 Windows x64 배포판의 `sculith.exe`를 실행하세요. `Install it now? [y/N]`에서 Enter만 누르면 현재 버전을 시작합니다. `Y`를 입력하고 Enter를 누르면 업데이트를 받습니다. 새 실행 파일로 `--check`가 실패하면 기존 실행 파일을 유지합니다. 성공하면 이전 파일을 `sculith-previous-<id>.exe`로 남기고 **실행 파일만 교체한 뒤 자동으로 시작**합니다. 시작 시 확인을 끄려면 `update-checks=false`로 설정하세요.
- **[수동 업데이트](distribution.md#manual-update-and-migration-from-alpha-2-or-alpha-3)**는 시작 전에 팩이나 플러그인도 바꿔야 할 때 사용하세요. 검증한 새 ZIP을 별도 폴더에 풀고 `sculith.exe`만 기존 서버 폴더로 복사하세요. 필요한 팩과 플러그인을 따로 교체한 뒤 그 폴더에서 `.\sculith.exe --check`를 실행하세요. `World folder`가 기존 월드와 일치하는지 확인하고, 다르면 시작 전에 `server.properties`의 `level-name`을 확인하세요.

`--check`는 월드를 열지 않고 설정과 바닐라 팩, 플레이어 저장 연동을 검사합니다. 실제로 서버가 시작되면 월드, 인벤토리, 플러그인과 리소스팩을 확인하세요. 문제가 있으면 서버를 종료하고 변경된 데이터를 따로 보관한 뒤, 업데이트 전 실행 파일과 설정·팩·월드·플러그인 데이터를 함께 복원하세요.

## 다음 단계

| 원하는 기능 | 설치 위치와 설정 |
| --- | --- |
| [커스텀 명령어·이벤트·폼](plugins.ko.md) | 서버의 `plugins/`에 Rust 또는 Wasm 플러그인을 넣습니다. |
| [몹·아이템·주민 거래](../packs/sculith-vanilla/README.md#한국어) | 같은 릴리스의 `sculith-vanilla.scpack`을 서버의 `packs/`에 넣고 `vanilla-modules`로 선택합니다. 기본값 `auto`는 팩이 있으면 전체를 켭니다. |
| [텍스처·소리·애니메이션](resources.ko.md) | 서버의 `resource_packs/`에 파일을 두고 `engine.resource_pack.shared.*` 설정으로 배포합니다. |

세 기능은 함께 쓸 수 있습니다. 플러그인만 쓰려면 바닐라 팩 없이 시작해도 됩니다.

- 0.2.4부터 [역할 설정](roles.md#한국어)으로 OP 없이 TPS 확인이나 스폰 구역 건축 권한을 줄 수 있습니다.
- 0.2.5부터 [허용·거부 블록](roles.md#허용거부-블록)으로 건축 가능 구역을 지정할 수 있습니다.
- [월드 백업과 복원](world-snapshot.md)은 서버를 정상 종료한 뒤 진행하세요. 다른 폴더에 복원해 접속과 저장 상태를 확인한 후 교체합니다.
