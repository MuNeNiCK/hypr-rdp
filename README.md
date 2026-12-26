# hypr-rdp

Native RDP server for Hyprland.

- H.264 video with VA-API acceleration and automatic software fallback
- PipeWire audio forwarding
- Keyboard and mouse input
- Bidirectional text and image clipboard sync
- Bidirectional clipboard file transfer
- TLS certificates and optional session hooks

Requires **Hyprland 0.54+**. AVC420 is the default codec; AVC444 is experimental and currently uses software encoding.

## Installation

### Arch Linux (AUR)

```sh
yay -S hypr-rdp       # Stable release
yay -S hypr-rdp-git   # Latest git build
```

### Nix

```sh
nix run github:MuNeNICK/hypr-rdp#hypr-rdp -- --help
nix build github:MuNeNICK/hypr-rdp#hypr-rdp
```

Use `nix develop github:MuNeNICK/hypr-rdp#hypr-rdp` for a development shell.

### Prebuilt binary

Download from [GitHub Releases](https://github.com/MuNeNICK/hypr-rdp/releases):

```sh
tar xzf hypr-rdp-v*.tar.gz
sudo install -Dm755 hypr-rdp /usr/local/bin/hypr-rdp
```

Runtime dependencies: `libva`, `pipewire`, `libxkbcommon`, Linux-PAM,
and `pactl` for the default audio routing mode. Hardware encoding also needs
an appropriate VA-API driver. The software encoder uses bundled OpenH264.
Receiving clipboard files on the desktop also needs FUSE and `fusermount3`
(Arch: `fuse3`).

### Build from source

Install a current stable Rust toolchain, a C/C++ compiler, and development headers
for libva, PipeWire, libxkbcommon, Wayland, GBM, and Linux-PAM (Debian/Ubuntu: `libpam0g-dev`).

```sh
git clone https://github.com/MuNeNICK/hypr-rdp.git
cd hypr-rdp
cargo build --release --locked
sudo install -Dm755 target/release/hypr-rdp /usr/local/bin/hypr-rdp
```

Inbound clipboard file transfer requires the `client-to-server` Cargo feature,
enabled by default. To use software encoding with inbound transfer, build with
`--no-default-features --features client-to-server`.

## Quick start

Run as the same user as Hyprland, inside its session:

```sh
hypr-rdp -u user -p pass --bind 0.0.0.0:3389
```

Connect your RDP client to the machine's address on port 3389. Without `--bind`,
hypr-rdp listens on `127.0.0.1:3389`. A self-signed TLS certificate is generated
on first start; use `--cert` and `--key` to supply your own.

By default, hypr-rdp creates a headless output sized for the client. To capture
an existing monitor or set a fixed resolution:

```sh
hypr-rdp -u user -p pass --output DP-1
hypr-rdp -u user -p pass --resolution 2560x1440 --fps 60
hypr-rdp -u user -p pass --resolution 3024x1896 --scale 2
```

`--scale` applies only to the headless output. When starting outside the desktop
session, set `WAYLAND_DISPLAY`; set `HYPRLAND_INSTANCE_SIGNATURE` too if instance
discovery is ambiguous.

To let Windows DisplayControl set both the pixel resolution and desktop UI DPI
on an **existing headless output**, opt in explicitly:

```sh
hypr-rdp -u user -p pass --output native-rdp --follow-client-display
```

`--follow-client-display` defaults to false. With it, only a compositor-confirmed
`HEADLESS` backend with no rotation is accepted; DRM monitors, nested Wayland/X11
outputs and unknown backends are rejected before any client-driven monitor rule
is applied. An explicit output stays externally owned: hypr-rdp does not create,
remove, move, or restore it on disconnect. Each resize preserves its current
compositor position (for example `3200x0`), and commits the presentation and input
layout only after actual width, height **and scale** match. A config-reload watcher
reapplies the current client geometry if Hyprland's static monitor rule resets it;
this does not transfer ownership or alter its lifecycle.
The flag also enables client DPI on the default server-managed headless output;
managed outputs still return to their startup geometry and scale on disconnect.

The UI scale comes from `desktop_scale / 100`, never `device_scale`. DPI-only
events are supported. Hyprland 0.57.2 requires integral logical dimensions, so an
invalid scale is normalized using its nearest-valid search on the 1/120 scale
grid, at most 89 steps in either direction (higher wins a tie). For example,
`2560x1600` at Windows 175% uses actual scale `1.6666666666666667` (about 166.67%,
logical `1536x960`), not 200%; captured and encoded pixels stay `2560x1600`.
Normalization is logged; if no valid scale exists in that bound, the layout is
not committed. No global invalid-scale setting is changed. Existing H.264
dimension/even-pixel limits still apply. A configured `--resolution` continues
to pin the pixel resolution, but opt-in client DPI can still change UI scale.
Without this flag, explicit-output capture remains fixed-source and client DPI
does not reconfigure a monitor.

With configured username/password credentials, a new authenticated connection
replaces the current one.

## Configuration

Create `~/.config/hypr-rdp/config.toml`:

```toml
bind = "0.0.0.0:3389"
username = "user"
password = "pass"
# domain = "EXAMPLE"
fps = 30
# resolution = "1920x1080"
# scale = 2
# output = "DP-1"
# follow_client_display = false # true only for a headless output
# audio_mode = "mirror"
# keyboard_layout_policy = "compositor"
```

CLI arguments override the config file. Use `password_file` instead of `password`
to read a password from a file, or `--password-file` on the command line.

To use the desktop user's Linux password, set `auth_mode = "pam"` and remove
`username`, `password`, `password_file`, and `domain`. Install the appropriate
[PAM service](pkg/pam/) as `/etc/pam.d/hypr-rdp` (included in Arch packages).
PAM requires a TLS-capable client (FreeRDP: `/sec:tls`, without NLA) and allows
only the user running the existing desktop, one connection at a time.
Clients must supply credentials in TLS mode; mstsc may require saved credentials
in Windows Credential Manager instead of displaying a password prompt.

Common settings are listed below. Config keys use underscores in place of hyphens.
Run `hypr-rdp --help` for all options.

| Option | Values / purpose | Default |
| --- | --- | --- |
| `--auth-mode` | `configured` credentials, Linux `pam`, or `none` | `configured` |
| `-d`, `--domain` | Separate NTLM domain for configured credentials | unset |
| `--pam-service` | PAM service name | `hypr-rdp` |
| `--capture-mode` | `wlr` or `ext` capture protocol | `wlr` |
| `--egfx-codec` | `avc420`, experimental `avc444`, `auto`, or `clearcodec` (lossless, damage-only ClearCodec instead of H.264 for EGFX clients) | `avc420` |
| `--h264-backend` | `auto`, `software`, or `vaapi` | `auto` |
| `--bitrate` | Video bitrate in bits/s | `10000000` |
| `--quality` | H.264 quality, 0–51 (lower is better) | `23` |
| `--rate-control` | `vbr` or `cqp` | `vbr` |
| `--fps` | Maximum frame rate | `30` |
| `--audio-mode` | `redirect` to RDP, `mirror` local playback, or `off` | `redirect` |
| `--keyboard-layout-policy` | `client` layout or existing `compositor` keymap | `client` |
| `--config` | Config file path | `~/.config/hypr-rdp/config.toml` |
| `--file-transfer-mode` | `both`, `to-client`, `to-server`, or `off`; directions are relative to the RDP client | `both` |
| `--file-transfer-max-entries` | Selection entry budget, including skipped entries; maximum `100000` | `10000` |
| `--file-transfer-max-chunk-bytes` | Maximum bytes per read request | `8388608` |

Clipboard file transfer copies files or folders in either file manager and
pastes them into the other; the RDP client must support clipboard file
streaming. Cut acts as copy and source files are never deleted, so keep them
unchanged until the transfer finishes. When the client negotiates clipboard-data
locking, an active paste can keep reading its original selection after another
selection is copied. Up to four replaced inbound selections are retained until
their locks are released; older selections are cancelled at that limit. Without
locking, wait for a transfer to finish before copying another selection.

### Session hooks

Run commands when a session starts and ends:

```toml
on_session_start = "hyprctl dispatch 'hl.dsp.dpms({ action = \"off\", monitor = \"eDP-1\" })'"
on_session_end = "hyprctl dispatch 'hl.dsp.dpms({ action = \"on\", monitor = \"eDP-1\" })'"
```

On Hyprland 0.54–0.56, use `"hyprctl dispatch dpms off eDP-1"` and `"hyprctl dispatch dpms on eDP-1"` instead.

Commands run as the hypr-rdp user through `/bin/sh -c`, after session establishment
and on disconnect (including service stop). They run in order, waiting up to
10 seconds for the previous command; timed-out commands are not killed.

For screen blanking, name a local monitor that is not being captured. Blanking
all outputs or the captured output also interrupts the remote display.

Note that `dpms off` only blanks the panel; the monitor stays in Hyprland's
layout, so focus and new windows can still land on it. When using the managed
headless output and you want all workspaces and windows on the RDP screen,
disable the local monitor instead of blanking it:

```toml
on_session_start = "hyprctl eval 'hl.monitor({ output = \"eDP-1\", disabled = true })'"
on_session_end = "hyprctl eval 'hl.monitor({ output = \"eDP-1\", mode = \"preferred\", position = \"auto\", scale = \"auto\" })'"
```

On Hyprland 0.54–0.56, use `"hyprctl keyword monitor eDP-1,disable"` and
`"hyprctl keyword monitor eDP-1,preferred,auto,auto"` (or your desktop's own
monitor toggle script if you use custom monitor settings).

## License

MIT
