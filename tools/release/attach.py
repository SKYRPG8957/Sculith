"""Resume a verified GitHub release draft. Never overwrite an asset or publish the draft."""
import json
import os
from pathlib import Path
import subprocess

from build_content import VERSIONS, digest


def manifest(windows, content, revision):
    paths = [
        windows / f"sculith-windows-x64-{revision[:12]}.zip",
        content / "sculith-vanilla.scpack",
        *(content / f"sculith-companion-{v}.jar" for v in VERSIONS),
    ]
    files = {}
    for asset in paths:
        signature = asset.with_suffix(asset.suffix + ".sha256")
        checksum = digest(asset)
        if signature.read_text(encoding="ascii").rstrip("\r\n") != f"{checksum}  {asset.name}":
            raise ValueError(f"Checksum or filename mismatch for {asset.name}")
        for path, sha in ((asset, checksum), (signature, digest(signature))):
            files[path.name] = (path, path.stat().st_size, "sha256:" + sha)
    return files


def missing(release, files, tag, revision, release_id):
    if not (
        release["id"] == release_id and release["tag_name"] == tag
        and release["draft"] and release["prerelease"] == ("-alpha." in tag)
        and release["target_commitish"] == revision
    ):
        raise ValueError("Release draft changed during validation")
    pending = files.copy()
    for item in release["assets"]:
        known = pending.pop(item["name"], None)
        if not known or item["state"] != "uploaded" or known[1:] != (item["size"], item["digest"]):
            raise ValueError(f"Unexpected or mismatched release asset: {item['name']}")
    return [path for path, _, _ in pending.values()]


def main():
    repo, tag = os.environ["GITHUB_REPOSITORY"], os.environ["RELEASE_TAG"]
    release_id, revision = int(os.environ["RELEASE_ID"]), os.environ["PACKAGE_REVISION"]
    files = manifest(Path(os.environ["RUNNER_TEMP"]) / "verified", Path("content"), revision)

    def remaining():
        response = subprocess.check_output(["gh", "api", f"repos/{repo}/releases/{release_id}"])
        return missing(json.loads(response), files, tag, revision, release_id)

    pending = remaining()
    if pending:
        subprocess.run(["gh", "release", "upload", tag, *pending, "--repo", repo], check=True)
    if remaining():
        raise ValueError("Some release files are still missing")
    print(f"Verified {len(files)} assets for {tag} at {revision}")


if __name__ == "__main__":
    main()
