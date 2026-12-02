# Installing and Updating Sculith

## Windows x64

1. Download the Windows x64 alpha ZIP and its matching `.zip.sha256` file. Both files are listed under Assets on the release page. [GitHub Releases](https://github.com/SKYRPG8957/Sculith/releases)
2. In PowerShell, run `Get-FileHash -Algorithm SHA256 -LiteralPath 'sculith-windows-x64-<revision>.zip'`. Compare the full hash with the one in the `.sha256` file.
3. Extract the server ZIP into an empty directory. Open `start.cmd` there to start the server. Use `start-local.cmd` for a local offline test.
4. Open `Settings.cmd` to edit the common settings. Run `start.cmd --check` from a terminal to see the effective configuration.

The server directory is the working directory for `sculith.toml`, `server.properties`, the world paths, and `plugins/`. Keep it in a location where the account running Sculith can write files.

## Updating a Server

1. Read the [compatibility information](compatibility.md) for the candidate revision. In the old server console, run `stop` and wait for it to save and exit.
2. Back up the server directory and any world or plugin directories configured outside it. Test the update on a copy when switching world formats or changing plugins.
3. Download the new ZIP and checksum from the official Sculith GitHub Releases and verify the SHA-256 as described above. Use `update.ps1` from the extracted package with the original ZIP and checksum file. The command below sets the execution policy for this PowerShell process only. The script verifies the archive, stages `sculith.exe` in the server directory before replacing the executable, and prints the path of the previous executable it saved. [GitHub Releases](https://github.com/SKYRPG8957/Sculith/releases)

   ```powershell
   powershell.exe -NoProfile -ExecutionPolicy Bypass -File 'C:\Downloads\Sculith\update.ps1' `
       -ArchivePath 'C:\Downloads\sculith-windows-x64-<revision>.zip' `
       -ChecksumPath 'C:\Downloads\sculith-windows-x64-<revision>.zip.sha256' `
       -ServerDirectory 'C:\Servers\Sculith'
   ```

4. Run `start.cmd --check` in the server directory, then start the server. Verify that your Java and Bedrock clients can join and that the world and plugins load. Rebuild native Rust plugins against the new server revision when updating their SDK dependencies.

To roll back, stop the new server, put the saved executable back at `sculith.exe`, and restart. If the update migrated data, restore the matching server backup before restarting.

## Building the Package

For other revisions, the manual GitHub Actions workflow builds the selected revision on Windows with the locked Rust dependencies. It smoke-tests the extracted archive and uploads a CI artifact for 14 days. Extract the Actions download to get the server ZIP and checksum. The server archive includes the source revision, corresponding source link, and license notices. [Package Windows workflow](https://github.com/SKYRPG8957/Sculith/actions/workflows/package-windows.yml)

To prepare an alpha, create a draft prerelease targeting the successful build's exact commit. Run [Attach Windows Alpha](https://github.com/SKYRPG8957/Sculith/actions/workflows/attach-windows-alpha.yml) with the package run ID and draft tag. Publish the draft once the verified ZIP and checksum appear under Assets.

### References for This Layout

- Endstone distributes a Windows archive with a launcher. Sculith packages its executable with the existing launchers and checks the extracted package on Windows. [Endstone package launcher](https://github.com/EndstoneMC/endstone/blob/23cb5758bdc070888cb89ecd1541ef25c4305b5c/.github/bundle/start.cmd)
- Allay checks a downloaded archive's hash before switching versions. Sculith verifies the archive before staging its executable and keeps the previous executable for rollback. [Allay launcher](https://github.com/AllayMC/AllayLauncher/blob/75ef468580bfa85e95481fc5179a59b9081b5ab5/src/allay_server.cpp)
- lip tracks package-owned files apart from server data. Sculith's updater applies that ownership model by replacing only the server executable. [lip file ownership](https://levimc.org/lip/reference/files.html)
