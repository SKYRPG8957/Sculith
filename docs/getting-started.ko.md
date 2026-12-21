# Windows에서 첫 Sculith 서버 열기

[English](getting-started.md) · [호환성 표](compatibility.md) · [업데이트와 복구](distribution.md)

[Sculith Windows x64](https://github.com/SKYRPG8957/Sculith/releases/latest)는 **Bedrock 1.26.70과 1.26.63**, **Java 26.4와 26.3** 접속을 지원합니다. 빈 폴더에서 새 월드나 기존 월드의 복사본으로 시작하세요. 지원 범위와 제한은 [호환성 표](compatibility.md)에서 확인할 수 있습니다.

두 Bedrock 버전은 같은 포트로 접속합니다. 서버 시작 로그에는 `Bedrock 1.26.70 (protocol 2259)`가 표시됩니다. Java 26.4와 26.3 모두 같은 Java 포트로 직접 접속합니다. Alpha 5에서 Java 26.4를 사용하려면 [프록시 설정](java-version-compatibility.md)을 따르세요.

## 1. 배포 파일 받기

1. [Windows 배포 페이지](https://github.com/SKYRPG8957/Sculith/releases/latest)에서 **Assets**를 펼칩니다.
2. `sculith-windows-x64-*.zip`과 이름이 같은 `.zip.sha256` 파일을 받습니다. 별도로 보이는 **Source code**는 직접 빌드할 때 쓰는 소스 코드입니다. 이 가이드에서는 Windows 패키지를 사용합니다.
3. ZIP을 내려받은 폴더에서 PowerShell을 열고 SHA-256 해시를 확인합니다. 출력된 전체 해시를 `.sha256` 파일 내용과 비교합니다.

   ```powershell
   Get-FileHash -Algorithm SHA256 -Path 'sculith-windows-x64-*.zip'
   ```

4. ZIP의 모든 파일을 쓰기 가능한 새 서버 폴더에 풉니다. 파일 탐색기에서 `sculith.exe`가 있는 폴더를 열고, 주소창에 `powershell`을 입력한 뒤 Enter를 누르면 해당 폴더에서 터미널을 열 수 있습니다. 배포된 실행 파일을 사용할 때는 Rust를 설치하지 않아도 됩니다.

## 2. 접속할 에디션 설정하기

서버를 시작하기 전에 설정 파일을 만듭니다.

```powershell
.\sculith.exe --init-server-properties
notepad .\server.properties
```

Bedrock 접속은 기본으로 켜져 있습니다. **Java 접속은 기본으로 꺼져 있습니다.** Java로 접속하거나 교차 플레이를 확인하려면 기존 설정을 다음과 같이 바꿉니다.

```properties
java-enabled=true
```

파일을 저장합니다. 일반적인 플레이에서는 기본 인증 설정을 유지하세요. 실행 중 설정을 바꿨다면 서버를 다시 시작해야 적용됩니다.

설정을 확인한 뒤 서버를 실행합니다.

```powershell
.\sculith.exe --check
.\sculith.exe
```

교차 플레이를 테스트할 때는 확인 결과에서 Bedrock과 Java가 모두 켜져 있어야 합니다. 새 설정의 기본 포트는 **Bedrock 19132**, **Java 25565**입니다. 설정 확인이 통과하면 다음 접속 단계에서 실제로 게임에 들어갈 수 있는지 확인합니다.

Windows에서 `sculith.exe`를 실행하면 새 버전이 있을 때 설치 여부를 묻습니다. Enter를 누르면 지금 버전으로 시작합니다. `Y`를 누르면 [업데이트](distribution.md)를 내려받고 새 실행 파일로 현재 설정과 팩을 검사합니다. 검사에 실패하면 기존 실행 파일을 유지합니다.

콘솔에 `Server is now running`이 표시될 때까지 기다리고 창을 열어 둡니다.

Bedrock을 켜면 서버는 TCP 연결과 UDP 전송을 모두 준비한 뒤 시작합니다. Windows에서 오류 10013 또는 10048이 나오면 다른 서버가 같은 포트를 쓰는지, Windows가 해당 포트를 예약했는지 TCP와 UDP 각각 확인하세요. 기본 구성에서는 두 프로토콜 모두 사용할 수 있는 번호를 `server-port`에 지정합니다. `server-udp-ports`를 설정했다면 UDP는 매핑의 **내부 포트**를 확인하세요. Java만 열려면 `java-enabled=true`와 `bedrock-enabled=false`를 함께 설정하세요.

## 3. 게임에서 접속하기

첫 교차 플레이 테스트는 서버 PC와 다른 기기를 **같은 로컬 네트워크**에 연결해서 진행하세요. Windows에서 `ipconfig`를 실행하면 사용 중인 네트워크 어댑터의 IPv4 주소를 볼 수 있습니다.

| 접속할 클라이언트 | 입력할 주소 |
| --- | --- |
| 서버와 같은 PC의 Java 26.4 또는 26.3 | 멀티플레이 → 직접 연결 → `127.0.0.1:25565` |
| 다른 기기의 Java 26.4 또는 26.3 | 서버 PC의 로컬 IPv4 주소 뒤에 `:25565`를 붙임 |
| 서버 추가가 가능한 다른 기기의 Bedrock 1.26.70 또는 1.26.63 | 주소는 서버 PC의 로컬 IPv4, 포트는 `19132` |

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

게임에서 `/tps true`를 입력하면 액션바에 현재 월드의 TPS와 서버의 틱 처리 시간(MSPT)이 표시됩니다. `/tps false`로 끌 수 있습니다. 화면이 끊길 때는 게임에서 측정한 FPS도 함께 기록해 주세요.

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

## 다음 단계

- [플러그인 빌드와 설치](plugins.ko.md)에서 두 에디션이 함께 쓸 수 있는 첫 명령어를 만들어 보세요.
- 0.2.4부터 [역할 설정](roles.md#한국어)으로 OP 없이 TPS 확인이나 스폰 구역 건축 권한을 줄 수 있습니다.
- 0.2.4 이후 개발 빌드에서 [허용·거부 블록](roles.md#허용거부-블록)으로 건축 가능 구역을 지정할 수 있습니다.
- [월드 백업과 복원](world-snapshot.md)은 서버를 정상 종료한 뒤 진행하세요. 다른 폴더에 복원해 접속과 저장 상태를 확인한 후 교체합니다.

[서버 운영 안내](README.md)에서 백업, 업데이트, 복구 절차를 확인하세요. 몹, 아이템, 주민 거래 등을 추가하려면 [Sculith Vanilla 설치 안내](../packs/sculith-vanilla/README.md#한국어)를 따르세요. 서버와 같은 릴리스의 Assets에서 `sculith-vanilla.scpack`을 받으세요. 텍스처·애니메이션 설정은 [리소스팩 안내](resources.ko.md)를 참고하세요.
