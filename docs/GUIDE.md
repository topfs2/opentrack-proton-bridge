# Configuration & Advanced Usage

This guide covers optional configuration, custom Wine prefixes, TrackIR Enhanced Mode keys, and how `opentrack-proton-bridge` works under the hood.

## Custom Wine / Lutris / Bottles Prefixes

For games outside Steam, pass the prefix directory directly (the folder containing `drive_c/` and `user.reg`). Without `--install` or `--uninstall`, the CLI inspects the prefix read-only:

```bash
# Inspect status (read-only)
./opentrack-proton-bridge --prefix /path/to/prefix

# Install
./opentrack-proton-bridge --prefix /path/to/prefix --install
```

If you have a prebuilt `NPClient64.dll` in a custom location, pass `--dll`:

```bash
./opentrack-proton-bridge --app-id 223750 --install --dll /path/to/NPClient64.dll
```

## Existing TrackIR / FreeTrack Installations

When listing prefixes, games that already have another TrackIR or FreeTrack client configured in `user.reg` are marked `[!]` along with the existing registry path.

Installing over an existing client would overwrite its `NPClient Location` / `FreetrackClient` registry keys, so the installer refuses by default. To proceed anyway (saving a one-time backup of `user.reg` to `user.reg.opentrack-proton-bridge.bak`), pass `--force`:

```bash
./opentrack-proton-bridge --app-id 223750 --install --force
```

If you installed with `--force` over an existing tracker, running `--uninstall` will detect the previous configuration in `user.reg.opentrack-proton-bridge.bak` and ask whether to restore its registry entries (or pass `--uninstall --restore` non-interactively). Otherwise, `--uninstall` only removes registry sections pointing to `C:\opentrack-proton-bridge\`, so another tracker's registry keys are never deleted.

## TrackIR Enhanced Mode Keys

Some TrackIR games require Enhanced Mode encryption keys to accept pose data. Provide a key table with `--keys`:

```bash
./opentrack-proton-bridge --app-id 223750 --install --keys /path/to/keys.csv
```

Two CSV formats are supported:

1. **OpenTrack's game list** (`facetracknoir supported games.csv`, 8 semicolon-separated columns).
2. **Simple 3-column CSV**:
   ```csv
   # profile_id, c1_hex, c2_hex
   1130, 0x11223344, 0x55667788
   ```

If `--keys` is omitted and the prefix does not already contain `np_keys.csv`, the installer automatically copies a key table if found next to `NPClient64.dll` (when using `--dll`), next to the `opentrack-proton-bridge` executable, in the current working directory, at `dll/np_keys.csv`, or in standard local OpenTrack installation directories (e.g. `/usr/share/doc/opentrack/settings/facetracknoir supported games.csv` or `/usr/share/opentrack/settings/facetracknoir supported games.csv`).

If OpenTrack is not installed locally, you can download `settings/facetracknoir supported games.csv` from the `opentrack/opentrack` repository on GitHub and pass it via `--keys`.

## DLL Environment Variables

These can be set in Steam Launch Options (e.g. `OPENTRACK_UDP_PORT=4243 %command%`) or your Wine environment:

| Variable | Default | Description |
| --- | --- | --- |
| `OPENTRACK_UDP_BIND` | `127.0.0.1` | IPv4 bind address for the UDP socket (set to `0.0.0.0` to accept packets over LAN). |
| `OPENTRACK_UDP_PORT` | `4242` | UDP port the DLL listens on for 48-byte OpenTrack packets. |
| `NPCLIENT_KEYS_PATH` | `C:\opentrack-proton-bridge\np_keys.csv` | Path inside the Wine prefix to the TrackIR Enhanced Mode key table. |

## What the Installer Changes

When installing into a prefix, `opentrack-proton-bridge`:

1. Copies the compiled DLL to:
   - `<prefix>/drive_c/opentrack-proton-bridge/NPClient64.dll`
   - `<prefix>/drive_c/opentrack-proton-bridge/FreeTrackClient64.dll`
2. Creates a one-time backup of `user.reg` at `<prefix>/user.reg.opentrack-proton-bridge.bak` (never overwritten on subsequent runs).
3. Atomically patches `user.reg` to set `"Path"="C:\\opentrack-proton-bridge\\"` under:
   - `[Software\\NaturalPoint\\NATURALPOINT\\NPClient Location]`
   - `[Software\\Freetrack\\FreetrackClient]`

Uninstalling (`--uninstall`) removes the DLLs, `np_keys.csv`, and both managed registry sections while preserving unrelated registry keys, subkeys, and user files.

## Troubleshooting

- **Changes to `user.reg` disappear after launching the game:** Make sure the game (and its `wineserver`) is fully closed before running the installer or uninstaller, otherwise `wineserver` may flush its in-memory registry over `user.reg`.
- **No head movement in-game:**
  - Verify OpenTrack is running with **Output → UDP over network** set to `127.0.0.1` and port `4242` (or your `OPENTRACK_UDP_PORT`).
  - Confirm nothing else is bound to UDP port `4242`.
  - If the game uses TrackIR Enhanced Mode, make sure a valid key table (`np_keys.csv`) is installed.
- **Multiple prefixes for the same App ID:** If the same game exists in more than one Steam library, pass `--prefix <PATH>` explicitly (the CLI prints the matching paths).
