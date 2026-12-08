# Frame shell development

WiVRn streaming with headset-local WayVR compositing: system UI, keyboard, native windows, raw PC desktops,
and one host-composited VR stream. The separate [Frame Monado](https://github.com/konsti219/frame-monado)
repository owns headset tracking, passthrough, floor estimation, compositor and timewarp.

## Work on it

```sh
git clone https://github.com/konsti219/frame-shell.git
cd frame-shell
just build-host
just build-headset
just run
```

`just` lists the recipes. `just run` serves the development PC server separately from the system-installed WiVRn. It stops the installed
user unit while running, uses private state under `out/host/`, selects the development OpenXR runtime, and
restores the installed service/runtime on exit. Normally launched Steam VR games use it. All servers,
development and installed, share `${XDG_STATE_HOME:-~/.local/state}/frame-desktop/capture-token`.
The first connection may ask you to select your monitors; subsequent sessions save and reuse replacement tokens.
Do not copy tokens into separate test directories: portal restore tokens are single-use. An explicit
`FRAME_SHELL_CAPTURE_TOKEN` overrides the shared path.

```sh
just deploy                       # bundle the builds and run its installer on the headset
just headset                      # build-headset, then deploy
just all                          # also builds ../frame-monado (FRAME_MONADO) and the host
just release                      # the release bundle from clean checkouts of HEAD and monado-rev
just flatpak                      # the PC Flatpak from HEAD, in WiVRn's Flatpak build container
just app <command> <arguments>    # launch explicitly against the development runtime
just ctl list-paired
just stop                         # recover after a killed just run
```

Nix supplies host dependencies; Podman supplies the ARM cross-compilation SDK. No NixOS rebuild is needed.
All sources and compilation stay on the PC. `FRAME_HEADSET` overrides the default SSH target `steamos@frame.local`.
For everyday installation, NixOS PCs import the flake's `nixosModules.host` and set
`services.frame-shell.enable`: the server with its host services as a user service (`frame-shell.service`), its
port, mDNS publishing and uinput (`inputUsers`). VR extras stay outside: `settings.openvr-compat-path` with the
flake's `xrizer` (the Frame's controller patches), `steamPackage` to start Steam games.
`wayvrctl` is the PC-side WayVR IPC client from this tree; the installer also links it into `~/.local/bin` on the headset, where
`wayvrctl apps` lists what runs on the headset and on each PC (the keyboard's top row). Patches for upstream packages
are in `nix/`.
`just build-host` refreshes `out/host/wayvrctl/bin/wayvrctl` for PC shortcuts.

The headset's "Desktop" app (WayVR's launcher) is SteamOS's nested Plasma (`steamos-nested-desktop`, as in
SteamVR) in a WayVR window. It is registered in memory by the shell and uses WayVR's normal app launch path.
The Plasma handler passes the Wayland socket by absolute path, hides Steam's autostart with temporary runtime
configuration, and stops the nested session together. No extra desktop entry, helper script or configuration
is installed; pinned apps and autostart retain their normal behavior.
Plasma's apps select their own X11/Wayland backends; outer Gamescope settings are cleared so Steam can run
as a desktop client instead of forcing gamepad mode or a Wayland backend it does not support.
Windows OpenXR games under x86-64 Proton/FEX use frame-monado's x86-64 client and the native ARM64 service.
Build/deploy the current frame-monado first: its shared `openxr_frame.json` selects the matching architecture.
The shell launcher also exposes Monado's IPC socket inside Steam's game containers.
Its `VR_OVERRIDE` selects a bundled xrizer for OpenVR and Proton's VR initialization, using the same
revision and Frame controller patches as the PC package (`nix/xrizer.json`). Both ARM64 and x86-64
clients are built by `just build-headset` and installed by `just deploy`; SteamVR's global runtime remains unchanged.
The dashboard's "Battery / performance" menu shows the battery as SteamVR reads it (Valve's charger service in
`/run/deckardcharger`), the power draw from the board's power monitors, and switches between two performance modes,
steamos-manager's profiles over `steamosctl`: "Streaming optimized" (Powersave: GPU capped at 629 MHz, CPUs at
2.04 GHz) and "Standard" (Performance, for native games). The mode is `~/.config/frame-shell/performance-mode`
(`streaming` or `standard`); the shell applies it at start and whenever something lifts it (Steam sets the GPU level
to auto when it starts), and `frame-shell.service` goes back to Performance when the shell stops. On battery the shell warns at 10, 5 and 1 %.

Steam's client runs as a WayVR app (X11 through a bundled `xwayland-satellite`, which SteamOS lacks); the launcher
clears the SteamOS session's Gamescope variables so it starts as the desktop client. Starting a game from the
dashboard or a pin starts Steam on WayVR's displays if it isn't running. Android games run through Lepton: the
shell's `PATH` holds `steamvr`, whose `path` gives Lepton a folder with frame-monado's Android client and a hard
link to Monado's socket (Lepton mounts it as the Android runtime), and `podman`, which uses the user's own session
bus and runtime folder when Steam runs in Plasma. `gamescope-0` links to WayVR's socket (KWin's in Plasma), the
Wayland display Lepton expects.

### PC keyboard controls for virtual panels

WayVR sets save virtual panels with their source, output resolution, pose and visibility. When you
select a set or reconnect its PC, Frame Shell recreates its missing panels. The host and headset's
available encoding and decoding resources determine how many panels can stream at once.
Existing virtual outputs stay alive across set switches. Closing a panel explicitly removes it from
every set, while disconnecting keeps the saved entry.

In the dashboard's PC tab, turn off **Automatically restore virtual panels in the active set** to
restore on demand. **Restore saved panels** restores the active set for the selected PC. A workspace
must still exist under the saved name. A window share first looks for the original window in the
same compositor session. Otherwise it matches the app ID and title, preferring the original
workspace and then the most recently focused window. If there is no match, Frame Shell restores
and remembers a blank output at the saved size and position. If restoration fails, Frame Shell
removes that saved panel from every set.
Replacement windows start in **Fixed resolution** to keep their saved output size.

Run `wayvrctl virtual-panel pick` in a PC terminal visible in the headset. The picker uses `fzf` for type-to-search,
arrow keys, Enter and Escape. It offers active panel actions and blank, window and workspace shares, including a
custom resolution. Bind free shortcuts in Hyprland Lua to open the picker and arm mouse drag.

```lua
hl.bind("SUPER + SHIFT + V", hl.dsp.exec_cmd("alacritty -e wayvrctl virtual-panel pick"))
hl.bind("SUPER + ALT + V", hl.dsp.exec_cmd("wayvrctl virtual-panel drag"))
```

Point at a shared physical monitor or virtual output and press the drag shortcut. The outline appears in the
headset when the PC is ready to accept input. Hold the left mouse button and move the mouse.
While held, the cursor is hidden and the panel can move beyond the edges of the desktop outputs.
The panel turns to face the headset as it moves and stays at its starting distance until you scroll.
Scroll for depth, hold Shift while scrolling for scale, or hold Ctrl for smaller adjustments. You can scroll
as soon as the shortcut is armed. With no mouse button held, pause scrolling to apply depth changes or release
Shift to apply zoom.
Right-drag a physical monitor to resize its VR panel live. Drag right or down to enlarge it, or left or up to
shrink it. The panel keeps its aspect ratio and the monitor keeps its desktop resolution.
Right-drag a virtual output to resize its resolution. The VR outline previews its new width and height.
A resized window share uses **Fixed resolution**. Press Delete while a virtual output is armed
and no mouse button is held to close it and remove it from its saved sets.
Release the mouse button to commit. Escape cancels. The outline disappears when the gesture ends, and you can
press the shortcut again as soon as you release. To target a different virtual panel from the output under
the cursor, choose the panel in the picker and select **Drag with mouse**. The capture arms before the mouse press.
Your regular Hyprland window-drag binding can stay in place.

The non-interactive commands work without `fzf`. Use the PC source and surface IDs from `list`.

```sh
wayvrctl --pretty virtual-panel list
wayvrctl virtual-panel add 1 --size 1600x1000 blank
wayvrctl virtual-panel nudge 1 2147483648 right --fine
wayvrctl virtual-panel focus 1 2147483648
wayvrctl virtual-panel resize 1 2147483648 1280x1440
wayvrctl virtual-panel fit 1 2147483648 window
```

`nudge` also accepts `up`, `down`, `left`, `nearer`, `farther`, `larger` and `smaller`. Move and scale commands
apply to the visible VR panel. With layout sync enabled, the host repositions the virtual output after the existing
debounce. The list holds the last reported window and workspace targets. Run `wayvrctl virtual-panel refresh 1` if
you need to refresh them before opening the picker.

Use **Display resolution** on a visible panel to change its actual virtual output mode. Dimensions must be even,
640–3840 pixels wide and 480–2160 high. A window share defaults to **Fit to window** and follows the settled size
of a single floating app. Tiled, fullscreen or constrained apps retain the last working mode, and the picker shows
the fit status. Choosing a resolution switches that panel to **Fixed resolution**. Mode changes preserve reachable
mouse edges and can shift adjacent virtual outputs to make room. If the layout has no room, move the panel first.

Drag a single floating app in **Fit to window** mode with your usual window gesture to move its VR panel.
Frame Shell moves the panel and turns it toward the headset when the window and pointer settle. Use the
drag shortcut above for moves beyond the desktop edges. **Auto-sync VR layout to desktop** snaps the virtual
output to a valid desktop position. Resizing the app on one axis keeps the other VR dimension the same.

To detach an app from its desktop, load the helper after your existing Hyprland move binding. Pass the
same chord and the path to the Frame Shell build of `wayvrctl`.

```lua
dofile("/path/to/frame-shell/scripts/hyprland-detach.lua")("SUPER + mouse:272", "/path/to/wayvrctl")
```

Drag toward an edge that opens onto empty space. Pause near the edge until **Drop to create panel** and the
VR outline appear, then release the mouse button to detach. Pull back to cancel or cross an edge that connects
to another output to move the app there normally. The new panel faces the headset at the parent output’s
viewing distance. A tiled app stays tiled and starts in **Fixed resolution**. A floating app stays floating
and starts in **Fit to window**.

Store optional PC picker defaults in `${XDG_CONFIG_HOME:-~/.config}/frame-shell/virtual-panels.json`.

```json
{
  "drag_gain": 0.0015,
  "default_resolution": [1920, 1080],
  "resolutions": [[2560, 1440], [1280, 1440]]
}
```

## Several PCs

A PC is identified by its WiVRn server cookie, which its packaged server and `just run` share
(`FRAME_SHELL_IDENTITY_DIR`). A manual address takes its PC's cookie once connected. Pins store the cookie; screen
windows are keyed `<cookie> <connector>` (known ones in `~/.config/wayvr/frame-shell-screens` on the headset).
PCs that connected once stay listed while offline.

The background PC (the newest started VR app, or one locked from its context menu) presents VR and gets the
microphone. Other connected PCs keep their desktops and speaker audio; while one of their overlays is visible, their
runtime hides their background app and they stream just the overlays with alpha. The headset composes all of them
in one OpenXR frame, background first, so a game from one PC can show with overlays from others. Secondary overlay
streams need the host runtime's background-visibility API (libmonado 1.12). Clicking the active VR app hides it,
clicking it again shows it; an overlay badge marks overlays.

## Source map

| What | Edit here |
| --- | --- |
| WiVRn client, server and shared wire protocol | `wivrn/` |
| Embedded shell, watch, windows, audio, floor UI | `wayvr/wayvr/src/` |
| PCs and their screens | `wayvr/wayvr/src/frame_hosts.rs` |
| Dashboard UI and layouts | `wayvr/dash-frontend/src/`, `wayvr/dash-frontend/assets/gui/` |
| PC host services: monitor capture, WayVR IPC, notifications, metrics, games | `desktop/src/` |
| Shell ↔ host messages | `wayvr/wayvr-ipc/src/frame.rs` |
| C ABIs (headset shell, PC host) | `wayvr/frame-abi/include/frame_abi.h` |
| Build and deploy recipes | `justfile`, `scripts/`, `Containerfile` |
| Headset launcher and service | `headset/` |

These are ordinary tracked source directories. Edit, build, commit and push here; there are no authoritative
ignored clones or patch export step. Client and server share one `wivrn/common/wivrn_packets.h`. Both C ABIs
are defined once in `frame_abi.h`; Rust gets them through bindgen at build time.

`desktop/` builds `libframe_host.a`, which the server links and starts per headset connection. `capture.rs`
streams monitors; `ipc_proxy.rs` tunnels WayVR IPC clients; `notifications.rs`
forwards VRCX and desktop notifications; `metrics.rs` and `games.rs` cover the watch and dashboard.
Host messages and commands travel through WiVRn's authenticated connection as opaque bytes.

`out/` contains ignored build products, caches and private pairing state. The build scripts
never copy source onto the headset. Headset outputs are under `out/headset/stage/frame-shell/`; the host runtime
manifest is generated at `out/host/openxr_wivrn-dev.json`.

See [ARCHITECTURE.md](ARCHITECTURE.md) for process ownership, ABI, wire messages and external interfaces.

## Monado dependency

The headset bundle carries Monado from `frame-monado`'s `main` branch: `just bundle` takes it from `FRAME_MONADO`'s
build (`just build` there), `just release` builds the commit in `monado-rev` (`just pin-monado` records frame-monado's
HEAD). `just deploy` restarts Monado only when its files changed. For runtime work alone, frame-monado's
`just deploy` replaces Monado in an existing install.

The installer (`headset/install.sh`, also in the bundle) puts everything in `~/.local/share/frame-shell` and only
these outside it: the systemd user units and a steamos-manager drop-in in `~/.local/share/systemd/user`, the
"Frame Shell" desktop entry and icon, the `~/.local/bin/wayvrctl` link, the session entry in `/etc/frame-monado`
and `/etc/sddm.conf.d` (sudo, only when it changes), and the default desktop session. `install.sh uninstall`
removes those and restores the previous default session; `--purge` also removes settings, pairing and calibration.

The PC server needs WiVRn's different Monado revision. That committed source is on `frame-monado`'s `wivrn`
branch, pinned in this repository's `flake.lock`. No runtime integration patches are applied during our builds.
To work on that dependency locally:

```sh
# In the frame-monado repository:
git worktree add ../frame-monado-host wivrn

# In frame-shell:
FRAME_HOST_MONADO=../frame-monado-host just build-host
```

Once the host runtime change is committed and pushed, update the pinned dependency with
`nix flake update host-monado`, rebuild, and commit the lock file.

## Upstream and checks

WiVRn and WayVR are Git subtrees (squashed imports of upstream WiVRn and the WayVR fork), so their source is in a
normal clone.

Validate host changes with `just build-host`, headset changes with `just build-headset`, and protocol changes with
both. Runtime changes belong in frame-monado. Deployment checks dynamic dependencies before replacing binaries.
Headset logs are available with:

```sh
ssh steamos@frame.local 'journalctl --user -u frame-shell.service -u monado.service -n 100 --no-pager'
```

### Streaming over Wi-Fi

The headset streams over home Wi-Fi only; the Frame's USB dongle isn't used (it lost 3–4× more frames than a good
5 GHz channel; the integration is on the `dongle` branch). The WiVRn tab shows the Wi-Fi link's signal and rates.

Error correction (WiVRn tab, `fec_percent` in the headset's `client.json`, default 10) adds erasure-code
parity to every VR and desktop frame; it applies live and costs only its share of the bitrate. Over home Wi-Fi at
100 Mbit/s, 10% repairs about half the lost frames.

Retransmission: when a frame's packets go missing,
the headset asks for exactly those (or, for VR, everything after the last one received when the frame's end didn't
arrive), and the PC resends them from the last 8 frames it keeps per stream. A complete newer VR frame isn't held
back for an older one's resend: the encoder only references frames the headset confirmed, so it decodes on its own.
Desktop frames decode in order, so a later one waits up to 40 ms for the resend before falling back to a keyframe. Desktop
keyframes are only sent on request (and every 20 s).

A frame decoded after the headset picked the frame for its display slot is shown one slot late and the next one is
skipped: a jump while the picture moves (the WiVRn tab's "repeated frames"). The PC aims to have frames decoded the
99.5th percentile of its frames' delivery plus the frame margin (WiVRn tab, `frame_margin_ms`, default 1) before
that; a larger margin trades that much latency for fewer late frames. When a frame's packets stop before its end,
the headset asks for the rest after 3 ms instead of waiting for the next frame.

Speaker and microphone audio go over the stream socket (UDP) instead of the TCP control connection, whose resends
after a lost packet stall everything behind it (up to its ~200 ms timeout). Each chunk is sent again two chunks
(~6 ms) later and the receiver puts them back in order.

The WiVRn tab shows the Wi-Fi link (signal, rates) and the VR stream's freezes over 50 ms in the last 5 s.

### Defoveation in the runtime

With frame-monado's `XR_FRAME_foveated_projection`, the client copies the decoded (foveated) frame 1:1 and attaches
the per-axis foveation segments to the projection layer; Monado expands it in its distortion pass. That skips the
client's full-size pass (1.75 → 0.45 ms GPU) and a 3240² write and read per frame, for ~1 ms more in Monado's pass:
~0.5 W less in the spin test. Alpha streams, the stream GUI's dimming and the foveation tint use the old pass;
`runtime_defoveation: false` in `client.json` forces it.

### Eye expressions

The headset client runs Babble Frame Runtime 1.1's two-stage eye kit (vendored in `wivrn/client/frame_eyes/babble/`,
GPL-3.0; the models are downloaded by `just build-headset`) on the raw eye-camera frames from Valve's `dsp_service`,
through ExecuTorch (cross-built into the build container): stage 1 gives lid openness, pupil centre and widen per eye,
stage 2 the pupil diameter in mm from a full-resolution crop around that centre. Lids are calibrated to the wearer
(neutral, and how far the eyes close) after a few seconds and again each time the headset is put on; widen and
pupil dilation are the mean of both eyes, as Babble sends them by default; per-eye gaze comes from Valve's eye
tracker (`/dev/shm/eye-server.mmap`) with the shell's click calibration. The `from_headset::frame_eyes` packet
carries them over the stream socket, and the server sends them to VRChat's native tracking OSC endpoints: per-eye
gaze as `/tracking/eye/LeftRightPitchYaw` (capped at ±45°, smoothed with a One Euro filter between Babble Frame Runtime's light and middle presets), the mean lid closure as `/tracking/eye/EyesClosedAmount`,
and a `/tracking/face/v1` blob with the matching `EyeLook*` keys (45° is 1), `EyeClosed*`, `EyeWide*`, and pupil size
as `EyeDilation*` above the wearer's baseline and `EyeConstrict*` below it.
The WiVRn tab's eye tracking line shows the update rate and whether it is still calibrating.

- Headset `client.json`: `eye_expressions` (default on), `eye_expressions_divisor` (one model update per that many
  camera frames, default 1). The cameras run at frame-monado's `frame.eye_tracking_fps` (default 36).
  At divisor 1, increasing 15 to 72 Hz measured about +0.5 W and +17% of one CPU core for the eye process
  plus shell in a panel-on idle test.
- Server config: `eye-osc` (`host:port`, default `127.0.0.1:9000`; empty or `false` turns it off).

Server config `tracking-sample-ms` (default 6, upstream 3): the prediction step between the headset's tracking
samples of a device. Each sample is a runtime query and a packet; 6 ms halves them (~0.25 W on the headset in the
spin test), 12 ms saved nothing more.
