# Offline plugin package staging

Use a lock file from a **trusted publisher or operator** and a directory
containing the already-downloaded artifacts. The tool never downloads,
executes, installs, rolls back, or hot-reloads a plugin. It creates a fresh
staging bundle with artifacts in a subdirectory and writes a receipt last.
Do not use a running server's plugin directory as the cache or destination.

```sh
python3 tools/ops/plugin_plan.py verify plugins.json /staging/cache
python3 tools/ops/plugin_plan.py stage plugins.json /staging/cache /staging/candidate
```

The format is a JSON object with `"format": 1` and a `"plugins"` list.
Each entry requires `id`, `file`, `kind` (`wasm` or `native`), exact
`size` in bytes, and lowercase `sha256`. A native entry also requires
its numeric `abi`; the operator must supply `--native-abi` for the
actual target build. IDs and plain filenames are case-insensitively
unique; directory trees, archives and links are not scanned. The local
file's bytes must match the trusted lock before publication. An incomplete
destination without `receipt.json` is not a usable bundle.

Integrity pins do not establish publisher identity, compatibility of a
native binary, or safety of the module. The server still performs its own
signature/ABI, WIT linking and runtime checks. Retest and deploy separately
using a copy of the target server's complete configuration and data.
