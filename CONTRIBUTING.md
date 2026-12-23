# Contributing to BigLace

BigLace is written in Rust with GTK 4 and libadwaita. It drives the system's
`tailscale` client and moves sound and video with GStreamer.

## Build

`depends` and `makedepends` in [`pkgbuild/PKGBUILD`](pkgbuild/PKGBUILD) list every
package. The minimum versions are GTK 4.24 and libadwaita 1.10.

```sh
cargo build --release --locked
./target/release/biglace
```

To build and install the package from the main branch on GitHub, without your local
changes, run this from `pkgbuild/`:

```sh
makepkg -si
```

The package is built with `--no-default-features`, which leaves out the bundled
jemalloc allocator: Arch's hardened linker flags can't link it.

`usr/` mirrors the installed files, and the PKGBUILD copies it as it is.

## Checks

```sh
cargo test --all-targets --locked
cargo clippy --all-targets --locked --config 'build.warnings="deny"'
```

- [`clippy.toml`](clippy.toml) refuses calls that have a safer owner in the project, and
  each entry names that owner.
- `ast-grep scan` finds the calls Clippy cannot name; its rules are in [`rules/`](rules/).
- Do not run `cargo fmt` or `rustfmt`: the code is not formatted with them, and they rewrite
  lines you did not touch. Match the lines around your change.

BigLace also compiles for Windows and macOS. When you touch code outside
`target_os = "linux"`, or add a dependency, run Clippy for both from Linux:

```sh
scripts/check-targets.sh
```

It needs `podman` or `docker`, and it only checks types: it links nothing. Code that needs
Linux goes behind `src/os.rs` or in a module chosen by platform, and a feature the
platform lacks hides its control.

Check packaging files with `shellcheck`, `namcap` and `desktop-file-validate`.

## Translations

- Mark text for the interface with `tr!`, or with `trf!` when it has values in it.
- Each language is a file `locale/<language>.po`, named as gettext names it (`pt_BR`), and
  listed in `locale/LINGUAS`.
- To add a language, add its code to `locale/LINGUAS` and translate a copy of
  `locale/biglace.pot`.
- The compiled catalogs under `usr/share/locale/` are tracked. Compile the one you changed
  with `msgfmt --check` in the same commit.
- To try local catalogs, set `BIGLACE_LOCALEDIR` to their directory.

## Versions and releases

- The version is in `APP_VERSION` in [`src/main.rs`](src/main.rs), and in `Cargo.toml` and
  `Cargo.lock`. Keep the three equal.
- Every commit raises it: the middle number for a feature, the last one for a fix.
- Packages come from **gitrepo**, which publishes a GitHub release for each stable build.

## Layout

| Path | What it owns |
|---|---|
| `src/window/` | The window: device list, chat, rooms and dialogs |
| `src/tailscale.rs`, `src/tailscale/` | Talking to `tailscaled` and reading the devices |
| `src/panel.rs`, `src/invite.rs` | The BigScale panel and its invites |
| `src/server_setup.rs`, `src/server_setup/` | Installing BigScale on a server over SSH |
| `src/agent/` | The HTTP service through which one BigLace talks to another |
| `src/lan/` | Pairing and TLS on the local network |
| `src/remote/`, `src/access.rs` | The remote screen, and who may use it |
| `src/chat/`, `src/call.rs` | Messages, files, history and calls |
| `src/room/` | Rooms: voices, cameras, shared screens and the YouTube stream |
| `src/link.rs`, `src/clipboard/`, `src/webcam.rs` | The phone linked to the computer |
| `src/os.rs`, `src/os/` | What differs between Linux, Windows and macOS |
| `src/config.rs`, `src/secrets.rs`, `src/network.rs` | Settings, keyring and data kept per network |
| `src/tray.rs`, `src/tray/` | The tray icon |
| `usr/` | Installed files: desktop entry, icons, catalogs, stream videos, GNOME extension |
| `pkgbuild/` | The Arch Linux package |
| `wix/`, `.github/workflows/windows.yml` | The Windows installer |

The Windows installer needs a `big-gtk-kit` that takes `gdk4-wayland` only on Linux. The
revision pinned in `Cargo.toml` takes it everywhere, so linking for Windows and macOS fails.
