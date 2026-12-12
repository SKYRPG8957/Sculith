# Link a Bedrock and Java save

[한국어](#한국어)

Each edition supplies its own profile ID. Matching names or Microsoft accounts leave the two saves separate. Linking lets the owner of both profiles choose one player's world, position, inventory and experience for future play. Select the save carefully. Items and progress from the other save stay in its original file.

## Enable linking

1. Stop the server and back up the entire server directory. Enable both listeners and keep direct online authentication, Java encryption and player saving enabled. Proxy mode and `--offline` are incompatible with links.
2. In `server.properties` set `allow-player-links=true`. The default is `false`. Run `sculith.exe --check` on Windows or `./sculith --check` on Linux, then start the server normally.
3. Sign in to both editions at once. On the profile whose save you want to keep, enter `/sculith link keep <other player>`. Use the exact name shown on the server, including spaces. You can withdraw the offer with `/sculith link cancel`.
4. On the other profile, check the name and enter `/sculith link use <player to keep>` within 90 seconds. Only accept an offer from a profile you control. Wait for both clients to receive confirmation. Sign out of both editions.
5. Rejoin with either profile and check `/sculith link`. Verify the world, position, inventory and experience, then sign out and repeat with the other profile. Only one linked profile can play at a time.

OP status, permissions and the UUID seen by plugins still belong to each profile. A plugin that stores its own progress by UUID keeps separate records. Turning `allow-player-links` off stops new offers and preserves existing links.

## Recovery

The primary world's `players/links/` directory contains one record per pair. A `.pending` record awaits the first login after both sessions end. The server copies the chosen save into `players/data/<shared UUID>.dat` and marks the record `.json`. An interrupted activation can resume on login. Keep these files together when moving or restoring the world.

To return both profiles to their original saves, stop the server cleanly and back it up. Check the two profile UUIDs in the record. Move **only that pair's record** outside `players/links/`, retain its shared data file with the backup and run `--check` before starting again. The two original saves resume at their last separate logout. Later shared progress stays in the shared file. Restore the stopped backup to undo the rollback. If a record or its save is missing or damaged, restore a consistent backup before allowing either profile to play.

## 한국어

연동하면 한쪽의 월드·좌표·인벤토리·경험치를 두 에디션에서 이어 씁니다. 양쪽의 아이템을 합산하지 않습니다. OP 권한과 플러그인이 보는 UUID는 각 프로필에 남습니다.

1. 서버를 종료하고 전체 폴더를 백업합니다. 두 에디션의 접속과 정품 인증, Java 암호화, 플레이어 저장을 켜세요. 프록시나 `--offline` 모드에서는 연동할 수 없습니다.
2. `server.properties`에서 `allow-player-links=true`로 설정합니다. 기본값은 `false`입니다. `sculith.exe --check`로 설정을 확인한 뒤 서버를 켭니다.
3. 본인 소유의 두 프로필로 동시에 접속합니다. 진행 상황을 남길 쪽에서 `/sculith link keep <상대 이름>`을 입력합니다. 공백까지 정확히 입력하세요. 취소하려면 `/sculith link cancel`을 사용합니다.
4. 다른 쪽에서 요청자를 확인하고 90초 안에 `/sculith link use <남길 쪽 이름>`을 입력합니다. 양쪽에 성공 메시지가 뜨면 두 클라이언트 모두 접속을 종료합니다.
5. 한쪽씩 접속해 `/sculith link`로 연동 여부를 확인하고 월드·좌표·인벤토리·경험치가 복원되는지 살펴보세요. 연동 후에는 두 프로필 중 하나만 접속할 수 있습니다. 설정을 다시 끄면 새 연동만 막힙니다.

첫 재접속 때 서버가 선택한 기록을 기본 월드의 `players/data/<공유 UUID>.dat`로 복사하고 `players/links/`의 `.pending` 파일을 `.json`으로 바꿉니다. 중간에 꺼지면 다음 접속 때 이어서 처리합니다.

**원본으로 돌아갈 때**는 서버를 정상 종료하고 폴더 전체를 백업하세요. 파일 안의 두 UUID를 대조한 뒤 해당 연동 파일만 `players/links/` 밖으로 옮기고 `--check`를 실행합니다. 각 프로필은 연동 전 마지막 로그아웃 시점부터 다시 시작합니다. 연동 이후 진행 상황은 공유 파일에 남습니다. 원상복구할 때는 백업한 폴더를 통째로 복원하세요.
