# Bedrock 원거리 지형

일반 청크 밖의 해안선과 산등성이를 이미 조사한 지형으로 표시합니다. 원경은 화면에만 보입니다. 이 기능을 켜도 몹 스폰 범위와 시뮬레이션 거리는 그대로입니다.

## 설치

서버를 멈춘 뒤 같은 빌드에 포함된 구동기와 원경 팩을 함께 설치하세요. 팩 1.1.0에는 시간대에 따라 밝기를 바꾸는 렌더 컨트롤러가 들어 있습니다. 이전 버전의 구동기는 이 컨트롤러를 인식하지 못합니다.

1. 구동기 폴더에 이 폴더를 복사합니다. `distant-terrain/pack/manifest.json`과 `distant-terrain/mapping.json`이 있어야 합니다.
2. `server.properties`에 다음 설정을 넣습니다. 같은 키가 이미 있다면 기존 값을 수정합니다.

```properties
engine.resource_pack.shared.source="distant-terrain/pack"
engine.resource_pack.shared.mapping="distant-terrain/mapping.json"
engine.resource_pack.shared.required=true
```

3. 서버를 실행하고 Bedrock에서 팩을 받은 뒤 접속합니다. 서버 콘솔에 `Enabled packet-only Bedrock distant terrain`이 뜨는지 확인하세요.

이미 공유 팩이 있다면 원래 설정과 매니페스트를 유지하세요. 먼저 백업한 뒤, 이 팩의 `entity`, `models`, `textures`, `render_controllers` 아래 파일을 기존 팩의 같은 경로에 넣고 매핑의 `models` 배열에서 여섯 `sculith:lod_*` 항목을 추가하거나 교체합니다. 다른 장식 모델이 쓰는 `sculith_static` 컨트롤러는 그대로 두세요.

## 표시 범위

원경은 8·16·32블록 단위입니다. 물과 땅이 섞이거나 높이가 크게 달라지는 곳은 작은 타일을 유지합니다. 시간대에 따라 밝기는 바뀌지만 횃불이나 실내 조명을 블록별로 재현하지는 않습니다.

접속 기기의 메모리 등급에 따라 한 번에 12·20·32개까지 표시합니다. 아직 탐사하지 않았거나 표시 한도를 넘은 곳은 비어 보일 수 있습니다. 원경을 만들려고 새 청크를 생성하지 않습니다. 차원별 `sculith-lod`에 저장된 기존 조사 결과는 그대로 사용할 수 있습니다.
