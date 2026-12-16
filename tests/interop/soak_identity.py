"""Bind a staging observation to the expected Linux executable and saved CSV."""
from dataclasses import dataclass
import hashlib
import json
from pathlib import Path
import re
import stat
import os


MAX_CSV_BYTES = 16 * 1024 * 1024
MAX_PROOF_BYTES = 4096
SHA256 = re.compile(r"[a-f0-9]{64}")


def _fingerprint(info):
    return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def _digest(path, cap=None):
    with path.open("rb") as source:
        before = os.fstat(source.fileno())
        if not stat.S_ISREG(before.st_mode):
            raise ValueError("evidence or executable is not a regular file")
        digest = hashlib.sha256()
        count = 0
        while block := source.read(1024 * 1024):
            count += len(block)
            if cap is not None and count > cap:
                raise ValueError("capture evidence exceeds the supported size")
            digest.update(block)
        if count != before.st_size or _fingerprint(before) != _fingerprint(os.fstat(source.fileno())):
            raise ValueError("file changed while hashing evidence")
        return digest.hexdigest(), _fingerprint(before)


def _assert_pin(expected):
    if not isinstance(expected, str) or SHA256.fullmatch(expected) is None:
        raise ValueError("expected lowercase candidate SHA-256")


@dataclass(frozen=True)
class ProcessPin:
    executable: Path
    fingerprint: tuple

    def matches(self):
        try:
            return _fingerprint(self.executable.stat()) == self.fingerprint
        except OSError:
            return False


def pin_process(pid, expected):
    _assert_pin(expected)
    executable = Path("/proc") / str(pid) / "exe"
    actual, fingerprint = _digest(executable)
    pin = ProcessPin(executable, fingerprint)
    if actual != expected or not pin.matches():
        raise ValueError("running executable does not match the expected SHA-256")
    return pin


def write_proof(path, csv_path, expected, profile, interval, exit_code):
    _assert_pin(expected)
    digest, _ = _digest(csv_path, MAX_CSV_BYTES)
    proof = {
        "format": 1,
        "candidate_sha256": expected,
        "capture_sha256": digest,
        "profile": profile,
        "interval_seconds": interval,
        "capture_exit_code": exit_code,
    }
    with path.open("x", encoding="utf-8") as output:
        json.dump(proof, output, sort_keys=True)
        output.write("\n")


def verified_capture(path, csv_path, expected, profile, interval):
    with path.open("rb") as source:
        contents = source.read(MAX_PROOF_BYTES + 1)
    with csv_path.open("rb") as stream:
        if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
            raise ValueError("capture is not a regular file")
        csv_bytes = stream.read(MAX_CSV_BYTES + 1)
    return verify_capture_bytes(contents, csv_bytes, expected, profile, interval), csv_bytes


def verify_capture_bytes(contents, csv_bytes, expected, profile, interval):
    """Validate the exact captured bytes that the caller will interpret."""
    _assert_pin(expected)
    if len(contents) > MAX_PROOF_BYTES:
        raise ValueError("capture proof exceeds its size limit")
    if len(csv_bytes) > MAX_CSV_BYTES:
        raise ValueError("capture evidence exceeds the supported size")
    proof = json.loads(contents)
    if not isinstance(proof, dict) or type(proof.get("format")) is not int or proof["format"] != 1:
        raise ValueError("capture proof is not format 1")
    if proof.get("candidate_sha256") != expected:
        raise ValueError("capture candidate executable digest differs")
    if proof.get("profile") != profile or proof.get("interval_seconds") != interval:
        raise ValueError("capture profile or interval differs")
    if proof.get("capture_sha256") != hashlib.sha256(csv_bytes).hexdigest():
        raise ValueError("capture CSV has changed since the proof was recorded")
    status = proof.get("capture_exit_code")
    if type(status) is not int or status not in (0, 1):
        raise ValueError("invalid capture proof result")
    return status
