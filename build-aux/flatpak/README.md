# Flatpak packaging

The normal path is the IDE's header-bar Flatpak button (build → install →
launch, streaming into the Flatpak console tab). This file covers the
internals and the manual fallback.

## Files

- **`net.davidstrauss.Taste.json`** — the flatpak-builder manifest. The vte
  module is pinned by tarball sha256 (the GNOME runtime doesn't ship libvte
  for apps); bump the URL + hash together when updating.
- **The `git` module** builds git from kernel.org's tarball, pinned by
  sha256 (check it against kernel.org's signed `sha256sums.asc` when
  bumping). It is not the git the IDE's commands use — those reach the
  host's through `flatpak-spawn --host` — but the one it runs CONFINED
  (`taste_git::cli::confined`: Landlock and seccomp, read the folder,
  write nothing, no socket) to show a folder's status before its checkout
  is in the VM. A host program reached through `flatpak-spawn` is beyond
  any confinement the app applies, so that git has to be in `/app`. It is
  built small: no Rust, Perl, Python, Tcl/Tk, gettext, curl, or expat (it
  only reads local repositories), and the daemon, server, and mail tools
  are cleaned out. Without it the folder's git simply is not shown until
  the checkout is placed.
- **`cargo-sources.json`** — generated from `Cargo.lock`, committed so
  builds are reproducible offline. Regenerate whenever `Cargo.lock`
  changes — in the devcontainer, since the host has no Python deps:

  ```sh
  # Pinned to a commit rather than `master`: this is a script we run, so
  # what it does must not change under us. Move the pin deliberately.
  curl -sfLO https://raw.githubusercontent.com/flatpak/flatpak-builder-tools/1fc32195e3e60fe5c97f0af646dec7a99df5962b/cargo/flatpak-cargo-generator.py
  podman run --rm -v "$PWD:/workspaces/taste-ide:z" --user root taste-ide-devcontainer \
    bash -c 'dnf install -y -q python3-aiohttp python3-tomlkit >/dev/null &&
             cd /workspaces/taste-ide &&
             python3 flatpak-cargo-generator.py Cargo.lock \
               -o build-aux/flatpak/cargo-sources.json'
  rm flatpak-cargo-generator.py
  ```

- `build/`, `repo/`, `.flatpak-builder/` — build artifacts, git-ignored.

## Manual build (what the IDE button runs)

```sh
flatpak install flathub org.flatpak.Builder   # one time

flatpak run org.flatpak.Builder \
  --force-clean --user --install --install-deps-from=flathub \
  --state-dir=build-aux/flatpak/.flatpak-builder \
  build-aux/flatpak/build \
  build-aux/flatpak/net.davidstrauss.Taste.json

flatpak run net.davidstrauss.Taste
```

## Sandbox notes (see docs/ARCHITECTURE.md → Flatpak)

- `--talk-name=org.freedesktop.Flatpak` is required: podman, agent
  subprocesses, and `git push` all run on the host via `flatpak-spawn --host`.
- `--system-talk-name=org.freedesktop.UPower` lets the IDE ask whether the
  machine is on battery, which background indexing waits out
  (`crates/taste-app/src/power.rs`). Without it the IDE assumes mains.
- `--filesystem=home` is a stopgap until workspace selection goes through
  the file portal.
