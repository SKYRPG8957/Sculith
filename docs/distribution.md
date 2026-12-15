# Installing and Updating Sculith

Installing for the first time? Follow [Getting Started](getting-started.md) or [한국어 시작 가이드](getting-started.ko.md) for configuration, enabling Java crossplay, and joining from the game. This page covers package verification, updates, and rollback.

## Windows x64

1. Download the Windows x64 ZIP and its matching `.zip.sha256` file. Both files are listed under Assets on the release page. [GitHub Releases](https://github.com/SKYRPG8957/Sculith/releases/latest)
2. In PowerShell, run `Get-FileHash -Algorithm SHA256 -LiteralPath 'sculith-windows-x64-<revision>.zip'`. Compare the full hash with the one in the `.sha256` file.
3. Extract the ZIP into an empty server directory and double-click `sculith.exe`.

Sculith creates `server.properties` on the first normal start. To generate it before starting the world, run `.\sculith.exe --init-server-properties` from the extracted server directory. Edit that file to change server settings; Java crossplay requires `java-enabled=true`. The server account needs write access to the server directory, which also holds worlds and `plugins/`. On the first normal startup with a legacy config, Sculith merges the old TOML and properties, saves byte-for-byte backups, and uses the new `server.properties`.

From the server directory, run `.\sculith.exe --check` in PowerShell or `./sculith --check` on Linux to see the effective configuration. The `--offline` option is for local testing on the server machine: it binds to loopback, disables online authentication, and disables LAN announcements. Use a normal start when another device needs to join.

## Optional files

The Windows ZIP, Sculith Vanilla and Companion each have a separate SHA-256 file. Download the server and any optional files from the same release.

| Download | Where it goes |
| --- | --- |
| `sculith-vanilla.scpack` | Server `packs/` folder. Select modules in `server.properties`. |
| `sculith-companion-26.4.jar` or `sculith-companion-26.3.jar` | Java client's `mods/` folder. Choose one matching the game version. See [Companion installation](../companion/README.md). |

The startup updater replaces the server executable only. Back up and update optional files separately.

Keep `packs/sculith-vanilla.scpack` and `server.properties` with your [Sculith Vanilla](../packs/sculith-vanilla/README.md) backup. After replacing the executable, run `--check` and confirm the enabled modules before opening a world. To roll back, restore the matching engine, pack and world backup together.

## Updates

Update checks are on by default for fresh Windows installations. A published build with the built-in updater checks for updates when `sculith.exe` starts interactively. Stable installations receive newer stable releases. Alpha installations receive a newer stable release when one is available, or the newest eligible alpha. A stable release supersedes numbered alphas of the same version.

Press Enter to start the installed version or type `Y` to update. Sculith verifies the downloaded ZIP and checks that the new executable reports the release's full commit ID. It runs `--check` with your current settings and packs before replacing anything. If a check fails, the installed executable stays in place. On success Sculith saves the old executable as `sculith-previous-<id>.exe` and starts the new one.

Run `.\sculith.exe --version` to see the installed version and `.\sculith.exe --build-revision` to check its source commit. Each release ZIP includes the corresponding source link and license notices. [GitHub Releases](https://github.com/SKYRPG8957/Sculith/releases/latest)

To skip update checks on subsequent starts, set `update-checks=false` in `server.properties`. To skip them for a terminal session, set `SCULITH_NO_UPDATE=1` before starting Sculith. In PowerShell, run `$env:SCULITH_NO_UPDATE = '1'`. Offline starts and configuration checks skip update checks.

### Manual update and migration from Alpha 2 or Alpha 3

Use these steps once to move an Alpha 2 or Alpha 3 installation to the executable with built-in updates. You can also use them to install a specific release manually.

1. Run `stop` in the existing server console and wait for the process to exit. Back up the server directory and any world or plugin directories configured outside it. Keep a copy of the previous `sculith.exe` in the backup. Test upgrades that change world formats or plugins on a copy of the server.
2. Download the new ZIP and its matching `.zip.sha256` file. Verify the full ZIP hash as described above and extract it into a separate directory. Keep the ZIP with its source and license notices. [GitHub Releases](https://github.com/SKYRPG8957/Sculith/releases/latest)
3. Copy only `sculith.exe` from the extracted ZIP into the existing server directory. If you want update prompts and your existing `server.properties` has `update-checks=false`, change it to `true`. Run `.\sculith.exe --check` there and then open `sculith.exe`. Verify that the world and plugins load and that Java and Bedrock clients can join. Rebuild native Rust plugins against the new revision when updating their SDK dependencies. [Compatibility information](compatibility.md)

After migration, you can delete the package's old `start`, `start-local`, `Settings`, and `diagnose` scripts (`.cmd` or `.bat`), along with `check-update.ps1` and `update.ps1`.

### Roll back

Run `stop` in the new server console and wait for the process to exit. Copy the saved `sculith-previous-<id>.exe` or the executable from your manual backup to `sculith.exe` in the server directory. If the upgrade changed the world, configuration, or plugin data in a way the previous version cannot read, keep a separate copy of the updated data and restore the matching pre-upgrade backup, including any configured external directories. Run `.\sculith.exe --check` and start the restored server.

## Building the Package

The manual GitHub Actions workflow builds the selected revision on Windows with the locked Rust dependencies. It smoke-tests the extracted `sculith.exe` directly, including loading a native Rust test plugin and reopening the saved world after a restart. Select `verify_only` to run the package checks without uploading anything. Otherwise the workflow stores the CI artifact for 14 days. Extract the Actions download to get the server ZIP and checksum. The server archive includes `SOURCE.txt` with the revision and corresponding source link, along with the license and upstream notices. [Package Windows workflow](https://github.com/SKYRPG8957/Sculith/actions/workflows/package-windows.yml)

The [Rust workflow](https://github.com/SKYRPG8957/Sculith/actions/workflows/rust.yml) also accepts `verify_candidate` for [cross-edition release checks](release-checks.ko.md). It calls the Windows tests in verification mode and keeps the release unpublished.

When publication has been approved, create a draft targeting the successful build's exact commit. Use `vX.Y.Z` for a stable release or `vX.Y.Z-alpha.N` with the prerelease flag for an alpha. Run the Attach Windows Release workflow with the package run ID and draft tag. The workflow checks the package against the source revision and reruns the Windows smoke tests on the original ZIP. It builds the optional pack and both Companion JARs from that same checkout, with pinned build dependencies. Re-running it for the same draft adds missing files and stops if any existing file has an unexpected name, digest or size. It leaves publication to the release owner.

Confirm all four downloads and their checksums are present. Check that the ZIP SHA-256 under Assets matches the `zip_sha256` value in the package run before publishing. [Attach Windows Release workflow](https://github.com/SKYRPG8957/Sculith/actions/workflows/attach-windows-alpha.yml)

The updater follows lip's package file ownership model by replacing only `sculith.exe` and retaining the prior executable for recovery. [lip file ownership](https://levimc.org/lip/reference/files.html)
