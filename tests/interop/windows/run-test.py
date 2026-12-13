"""Measure the packaged Bedrock server on the local Windows PC."""
import argparse
from datetime import datetime
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

base = Path(__file__).resolve().parent
p = argparse.ArgumentParser()
p.add_argument("server", nargs="?", type=Path)
p.add_argument("--quick", action="store_true", help="two-player installation check")
p.add_argument("--client", type=Path, default=base / "bedrock-test-client.exe")
p.add_argument("--world", type=Path, default=base / "test-world", help="stopped flat test world to copy")
p.add_argument("--rpg", type=Path, help="RPG Wasm plugin built separately from the server")
p.add_argument("--output-dir", type=Path, help="directory for reports and logs")
args = p.parse_args()
possible = [args.server] if args.server else [base.parent / "Sculith/sculith.exe", base / "sculith.exe"]
server = next((s.resolve() for s in possible if s and s.is_file()), None)
if server is None:
    p.error("시험할 sculith.exe의 경로를 첫 번째 인수로 지정하세요.")
driver = base.parent / "bedrock_burst.py"
if not driver.is_file():
    driver = base / "tests/interop/bedrock_burst.py"
if not driver.is_file():
    p.error("tests/interop/bedrock_burst.py를 찾을 수 없습니다.")
repository = driver.parents[2]
client, world = args.client.resolve(), args.world.resolve()
if not client.is_file():
    p.error("--client에 빌드한 Bedrock 시험 클라이언트 경로를 지정하세요.")
if not (world / "level.dat").is_file():
    p.error("--world에 정지한 서버의 시험 월드 폴더를 지정하세요.")
plugins = [args.rpg] if args.rpg else [
    repository / "examples/sculith-rpg/target/wasm32-wasip2/release/sculith_rpg.wasm",
    server.parent / "plugins/sculith-rpg.wasm",
]
plugin = next((path.resolve() for path in plugins if path.is_file()), None)
if plugin is None:
    p.error("--rpg에 별도로 빌드한 sculith_rpg.wasm 경로를 지정하세요.")
results = (args.output_dir or base / "results").resolve()
if results == world or world in results.parents:
    p.error("결과 폴더는 원본 월드 밖에 지정하세요.")
results.mkdir(parents=True, exist_ok=True)
out = Path(tempfile.mkdtemp(prefix=datetime.now().strftime("%Y%m%d-%H%M%S-"), dir=results)) / "report.json"
players, seconds = (2, 8) if args.quick else (100, 60)
print(f"내 PC에서 {players}명 동시 접속, 16청크 시야, 64마리 몹, 필수 리소스팩과 RPG 회복을 시험합니다.", flush=True)
print(f"시험 결과 {out}", flush=True)
command = [sys.executable, "-X", "utf8", str(driver),
           "--server", str(server), "--world", str(world),
           "--client", str(client), "--rpg", str(plugin),
           "--players", str(players), "--play", str(seconds), "--pigs", "64",
           "--encounter", "--required-pack", "--require-budgets", "--port", "19374",
           "--output", str(out)]
with (out.parent / "driver.log").open("w", encoding="utf-8") as log:
    status = subprocess.run(command, cwd=base, stdout=log, stderr=subprocess.STDOUT).returncode
if not out.is_file():
    sys.exit(f"시험이 끝나기 전에 구동기나 클라이언트가 종료되었습니다. {out.parent}의 로그를 확인하세요.")
data = json.loads(out.read_text(encoding="utf-8"))
if "tick_summary" not in data:
    sys.exit(f"일부 접속 결과만 기록되었습니다. {out.parent}의 로그를 확인하세요.")
hardware = {"logical_processors": os.cpu_count(), "cpu": os.environ.get("PROCESSOR_IDENTIFIER")}
try:
    import winreg
    with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, r"HARDWARE\DESCRIPTION\System\CentralProcessor\0") as key:
        hardware["cpu"] = winreg.QueryValueEx(key, "ProcessorNameString")[0].strip()
except (ImportError, OSError):
    pass
try:
    import ctypes
    memory_kib = ctypes.c_ulonglong()
    if ctypes.windll.kernel32.GetPhysicallyInstalledSystemMemory(ctypes.byref(memory_kib)):
        hardware["installed_ram_gib"] = round(memory_kib.value / (1024 ** 2), 2)
except (ImportError, OSError, AttributeError):
    pass
with server.open("rb") as executable:
    data["server_sha256"] = hashlib.file_digest(executable, "sha256").hexdigest()
data["host"] = hardware
out.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
print(f"입장 {data['spawned']}/{players}명, 종료 때 접속 {data['survived']}명")
for name, label in (("join", "입장"), ("play", "플레이")):
    value = data["tick_summary"].get(name)
    reading = f"{value:.2f}ms" if value is not None else "미검증"
    print(f"{label} 중 틱 P95 최댓값 {reading}")
missing = [key for key, value in data["checks"].items() if value is None]
failed = [key for key, value in data["checks"].items() if value is False]
if failed:
    print("목표 미달", ", ".join(failed))
if missing:
    print("미검증", ", ".join(missing))
if data["all_budgets_met"]:
    print("목표 달성")
print(out)
sys.exit(status)
