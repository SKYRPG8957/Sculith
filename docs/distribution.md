# Installing and Updating Sculith

Installing for the first time? Follow [Getting Started](getting-started.md) or [한국어 시작 가이드](getting-started.ko.md) for configuration, enabling Java crossplay, and joining from the game. This page covers package verification, updates, and rollback.

## Windows x64

1. Download the Windows x64 ZIP and its matching `.zip.sha256` file. Both files are listed under Assets on the release page. [GitHub Releases](https://github.com/SKYRPG8957/Sculith/releases/latest)
2. In PowerShell, replace `<revision>` with the ID in your ZIP name and run `Get-FileHash -Algorithm SHA256 -LiteralPath 'sculith-windows-x64-<revision>.zip'`. Compare the full hash with the one in the `.sha256` file.
3. If the hashes match, extract the ZIP into an empty server directory and double-click `sculith.exe`.

Sculith creates `server.properties` on the first normal start. To generate it before starting the world, run `.\sculith.exe --init-server-properties` from the extracted server directory. Java crossplay requires `java-enabled=true`. The server account needs write access to the server directory, which also holds worlds and `plugins/`.

Run `.\sculith.exe --check` in PowerShell or `./sculith --check` on Linux **from the server directory**. It reads the effective settings, Vanilla selection and player links without migrating settings, opening the world, binding ports or starting plugins. Check `World folder` against the existing save and `Sculith content` against the expected modules. Verify resource packs and plugins on a test server.

Both normal startup and `--init-server-properties` can migrate legacy settings. If no versioned `server.properties` exists, Sculith merges legacy TOML and properties, saves the originals as `*.before-*.bak` and writes `server.properties`.

Use `--offline` only on the server machine. It binds to loopback and disables online authentication and LAN announcements. Use a normal start when another device needs to join.

## Optional files

The Windows ZIP, Sculith Vanilla and Companion each have a separate SHA-256 file. Download the server and any optional files from the same release.

| Download | Where it goes |
| --- | --- |
| `sculith-vanilla.scpack` | Server `packs/` folder. Select modules in `server.properties`. |
| `sculith-companion-26.4.jar` | Java 26.4 and 26.4.1 share this file. Check the release notes before using an older copy. |
| `sculith-companion-26.3.jar` | Java 26.3 only. |

Install one Companion JAR in the Java client's `mods/` folder. See [Companion installation](../companion/README.md).

## Updates

**Before starting either update path**, run `stop` and wait for exit. Back up the entire server directory and any external worlds or plugin data. Test on a copy with external paths pointing to copies too. The startup updater replaces **only `sculith.exe`** and immediately launches it. Use a manual update if you need to change [Sculith Vanilla](../packs/sculith-vanilla/README.md), plugins or configuration before the first start.

Update checks are on by default for fresh Windows x64 installations. The install prompt requires a published build and an interactive console. Headless starts with redirected input or output skip the prompt. Stable installations receive newer stable releases. Alpha installations receive a newer stable release when one is available, or the newest eligible alpha. A stable release supersedes numbered alphas of the same version.

At `Install it now? [y/N]`, press Enter to start the installed version. Type `Y` or `yes` and press Enter to download the update. Sculith verifies the ZIP and the new executable's full commit ID, then runs `--check` from the server directory. If a check fails, the installed executable stays in place. On success the previous executable is saved as `sculith-previous-<id>.exe`. Keep your separate world backup.

Run `.\sculith.exe --version` to see the installed version and `.\sculith.exe --build-revision` to check its source commit. Each release ZIP includes the corresponding source link and license notices. [GitHub Releases](https://github.com/SKYRPG8957/Sculith/releases/latest)

To skip update checks on subsequent starts, set `update-checks=false` in `server.properties`. To skip them for a terminal session, set `SCULITH_NO_UPDATE=1` before starting Sculith. In PowerShell, run `$env:SCULITH_NO_UPDATE = '1'`. Offline starts and configuration checks skip update checks.

### Manual update and migration from Alpha 2 or Alpha 3

Use these steps once to move an Alpha 2 or Alpha 3 installation to the executable with built-in updates. You can also use them to install a specific release manually.

1. [Stop and back up the existing server](#updates). Download the new ZIP and its matching `.zip.sha256` from [GitHub Releases](https://github.com/SKYRPG8957/Sculith/releases/latest). Verify the full ZIP hash and extract it into a separate directory. Keep the ZIP with its source and license notices.
2. Copy only `sculith.exe` from the extracted ZIP into the existing server directory. Keep `server.properties` and the folder named by `level-name`. Update optional files separately and [build native Rust plugins against the new server revision](compatibility.md#plugin--protocol-support).
3. Run `.\sculith.exe --check` in the existing server directory. After a successful check, open `sculith.exe` and decline any further update prompt. Verify that the world and plugins load and that clients can join.

After migration, you can delete the package's old `start`, `start-local`, `Settings`, and `diagnose` scripts (`.cmd` or `.bat`), along with `check-update.ps1` and `update.ps1`.

### Roll back

Run `stop` in the new server console and wait for the process to exit. Copy the saved `sculith-previous-<id>.exe` or the executable from your manual backup to `sculith.exe` in the server directory. If the upgrade changed the world, configuration, packs or plugin data in a way the previous version cannot read, keep a separate copy of the updated data and restore the matching pre-upgrade backup, including any configured external directories. Run `.\sculith.exe --check` and start the restored server. Press Enter to decline any update prompt.

## Building the Package

The manual GitHub Actions workflow builds the selected revision on Windows with the locked Rust dependencies. It smoke-tests the extracted `sculith.exe` directly, including loading a native Rust test plugin and reopening the saved world after a restart. Select `verify_only` to run the package checks without uploading anything. Otherwise the workflow stores the CI artifact for 14 days. Extract the Actions download to get the server ZIP and checksum. The server archive includes `SOURCE.txt` with the revision and corresponding source link, along with the license and upstream notices. [Package Windows workflow](https://github.com/SKYRPG8957/Sculith/actions/workflows/package-windows.yml)

The [Rust workflow](https://github.com/SKYRPG8957/Sculith/actions/workflows/rust.yml) also accepts `verify_candidate` for [cross-edition release checks](release-checks.ko.md). It calls the Windows tests in verification mode and keeps the release unpublished.

When publication has been approved, create a draft targeting the successful build's exact commit. Use `vX.Y.Z` for a stable release or `vX.Y.Z-alpha.N` with the prerelease flag for an alpha. Run the Attach Windows Release workflow with the package run ID and draft tag. The workflow checks the package against the source revision and reruns the Windows smoke tests on the original ZIP. It builds the optional pack and both Companion JARs from that same checkout, with pinned build dependencies. Re-running it for the same draft adds missing files and stops if any existing file has an unexpected name, digest or size. It leaves publication to the release owner.

Confirm all four downloads and their checksums are present. Check that the ZIP SHA-256 under Assets matches the `zip_sha256` value in the package run before publishing. [Attach Windows Release workflow](https://github.com/SKYRPG8957/Sculith/actions/workflows/attach-windows-alpha.yml)

The updater follows lip's package file ownership model by replacing only `sculith.exe` and retaining the prior executable for recovery. [lip file ownership](https://levimc.org/lip/reference/files.html)
