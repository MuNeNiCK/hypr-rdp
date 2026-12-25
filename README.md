# hypr-rdp

Native RDP server for Hyprland.

- H.264 video with VA-API acceleration and automatic software fallback
- PipeWire audio forwarding and optional client microphone redirection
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
# audio_mode = "mirror"
# microphone = true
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
| `--microphone` | Request client microphone redirection over MS-RDPEAI. Use `--microphone=false` to override the config | `false` |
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

### Client microphone

Set `microphone = true` in the server config or pass `--microphone`. Enable
microphone redirection in the RDP client and reconnect. For Windows App on
macOS, edit the PC and select **Devices & Audio → Microphone**. Select
**RDP Microphone** as the input in the Linux application.

The server requires authentication and the client's audio capture flag. The
PipeWire source appears after the client negotiates a supported PCM format.
Client capture starts when a Linux application begins reading **RDP Microphone**.
It stops after the last reader closes and can start again when an application
reopens the source. The source is removed when the RDP session disconnects.

On macOS, grant Windows App microphone access in **System Settings → Privacy &
Security → Microphone** if prompted. Any application with access to the server's
PipeWire session can read the virtual source. Microphone redirection is disabled
by default and is independent of the `audio_mode` playback setting.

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
