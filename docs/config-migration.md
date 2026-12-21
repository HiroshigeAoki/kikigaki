# Migrating settings from koe or hitorigochi

kikigaki reads `~/.config/kikigaki/config.toml`. If the file is missing, it uses defaults. It does not migrate settings automatically or notify you about files at the old paths.

1. Open the file you used previously, either `~/.config/koe/config.toml` or `~/.config/hitorigochi/config.toml`.
2. If `~/.config/kikigaki/config.toml` already exists, merge the settings you want by hand without overwriting the file. Otherwise, create `~/.config/kikigaki/` if needed and copy the old `config.toml` into it.
3. Review any explicit paths in the destination file. To use the current defaults, omit the corresponding top-level keys.
   - `metrics_path` defaults to `~/Library/Logs/kikigaki/latency.jsonl`.
   - `replace_file` defaults to `~/.config/kikigaki/replace.toml`.
4. Copying `config.toml` does not copy the separate replacement dictionary. If you have an old `replace.toml`, copy it manually to `~/.config/kikigaki/replace.toml`. If the destination already exists, merge the rules by hand without overwriting it. To keep using the old file in place, set `replace_file` to its path instead.

## Remote engine settings

kikigaki rejects the six keys below at the top level. Move each one into the `[remote]` table under its original name. If the table already exists, merge the values there. Keep `[asr]`, `[vad]` and `[punct]` in their own tables.

| Old top-level key | New key |
| --- | --- |
| `ws_url` | `remote.ws_url` |
| `hayamimi_dir` | `remote.hayamimi_dir` |
| `python` | `remote.python` |
| `spawn_sidecar` | `remote.spawn_sidecar` |
| `extra_args` | `remote.extra_args` |
| `connect_timeout_ms` | `remote.connect_timeout_ms` |

For `remote.python`, use the absolute path to the Python executable. kikigaki expands a leading `~/`. To select the remote engine, set `engine = "remote"` at the top level before any table headers. This requires a build with the `remote-engine` feature.
