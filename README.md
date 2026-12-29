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
Receiving clipboard files or mounting redirected client drives also needs FUSE
and `fusermount3` (Arch: `fuse3`). Drive mounts honor `FUSERMOUNT_PATH`, including
the helper supplied by the Nix wrapper.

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

Redirected client drives require the independent `drive-redirection` feature,
also enabled by default. Software-only builds can enable either feature or both:
`--no-default-features --features client-to-server,drive-redirection`.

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
# keyboard_layout_policy = "compositor"
# drive_mode = "read-only"
# drive_mount_dir = "/home/user/RDP-Drives"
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
| `--drive-mode` | Redirected client drives: `off`, `read-only`, or `read-write` | `off` |
| `--drive-mount-dir` | Private directory for per-session client-drive mounts | `$HOME/RDP-Drives` |

Clipboard file transfer copies files or folders in either file manager and
pastes them into the other; the RDP client must support clipboard file
streaming. Cut acts as copy and source files are never deleted, so keep them
unchanged until the transfer finishes. When the client negotiates clipboard-data
locking, an active paste can keep reading its original selection after another
selection is copied. Up to four replaced inbound selections are retained until
their locks are released; older selections are cancelled at that limit. Without
locking, wait for a transfer to finish before copying another selection.

### Redirected client drives

This is native RDPDR drive redirection, separate from clipboard transfers and
`file_transfer_mode`. In Windows Remote Desktop Connection (`mstsc`), select the
drives under **Local Resources → More → Drives**, then connect to a server started
with `--drive-mode read-only` or `--drive-mode read-write`.

The desktop sees the client's exports below
`$HOME/RDP-Drives/session-*/drive-*` (or `drive_mount_dir`), not
`~/thinclient_drives`. Visible entries appear only after a successful FUSE mount.
Run the server as the desktop user, not root. The mount root must be a real,
private directory with trusted ancestors; symlink roots and unsafe writable
ancestors are rejected. Disabled mode creates no mount directory and advertises
no drives; requesting enabled mode without its Cargo feature is an error.

Start with read-only mode: every process running as the desktop user can access
the selected client data while connected. Read-write mode lets those processes
modify or delete client files. Only redirect drives you trust the remote desktop
to access. Other local users are denied access; client permissions still apply.

Supported operations include directory browsing, reads, writes, ordinary
file-manager copies in both directions, create, rename, delete, truncate,
timestamps, the Windows readonly attribute, and volume capacity. Files use
independent remote handles and 64-bit offsets; UTF-16 names preserve Cyrillic
and emoji. Owner-only modes are a projection, not Windows ACL translation.
Creating links, ACL/xattr operations, ownership changes, and unrepresentable
POSIX lock operations return errors. Truncating files reporting multiple hard
links is refused; hard-link identities are not preserved. Reparse-point
traversal is unsupported, and concurrent client-side namespace changes cannot
be made fully POSIX-equivalent.

Writes and metadata changes wait for the corresponding client response.
`fsync`/`fdatasync` send FlushBuffers; clients without it return an error rather
than a durability acknowledgment. Append uses the RDPDR EOF marker and requires
client protocol minor version 0x000D or later; unsupported clients must reject
it, never fall back to a racy query-EOF/write sequence. Locks are limited to
operations representable by the client's mandatory byte-range locks.

Disconnect, replacement, device removal, and reinitialization invalidate old
handles and unpublish their mount entries. An open descriptor from an old
session cannot access the next client's files. Requests, buffers, live handles,
directory listings, and active/retired mounts have finite limits and timeouts;
a disconnected or unresponsive client produces I/O errors, not an indefinitely
blocked desktop operation.

#### Verification

The ignored `real_drive_redirect_` tests run a real FreeRDP client under Xvfb
against an isolated local server and exercise actual FUSE mounts. They require
`xfreerdp3`, `Xvfb`, FUSE, and no active desktop session. CI uses
`HYPR_RDP_TEST_CLIENT_DIR` for a separate client-source filesystem, viewed through
`bindfs --xattr-none --no-allow-other` to exclude WinPR's Linux DOS-xattr readonly
restoration bug. Server mount roots remain on the normal temporary filesystem.
FreeRDP versions without FlushBuffers or EOF-marker support are checked for
explicit failure and preservation of existing data, not counted as successful
durability or append interoperability.

Native Windows `mstsc` validation remains a separate manual check; the Linux
smoke is not evidence that it passed. Use only a temporary client test folder:

- With drive mode off, verify no client-drive mounts appear.
- In read-only mode, browse and copy Cyrillic/emoji paths; verify writes,
  rename, delete, and truncation fail without changing the client originals.
- In read-write mode, copy both ways and compare SHA-256, then exercise create,
  rename, nonempty-directory errors, deletion, readonly changes, and timestamps.
- Check a sparse file beyond 4 GiB, append alongside a client-side writer,
  byte-range lock conflicts, and successful FlushBuffers acknowledgments.
- Reconnect with a different export while retaining an old open descriptor;
  verify the old descriptor fails and only the new client's data is visible.
- Remove a redirected device and interrupt the client during I/O; verify
  bounded errors, removal of visible entries, and a working subsequent session.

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
