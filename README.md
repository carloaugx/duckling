<p align="center">
  <img src="assets/duckling.svg" alt="Duckling icon" width="96" height="96" />
</p>

<h1 align="center">Duckling</h1>

**Duckling** — a fast, lightweight, Linux-native **FTP, FTPS, SFTP, Amazon S3, and Azure Blob client** inspired by [Cyberduck](https://github.com/iterate-ch/cyberduck), written from scratch in **Rust** and packaged for Linux as **Flatpak** (Flathub-ready) and **AppImage** (~6 MB, no JVM required).

<p align="center">
  <img src="assets/screenshots/app.png" alt="Duckling running on Linux" width="760" />
</p>

## Inspiration & Credits

Duckling is inspired by the clean, distraction-free single-pane workflow of **[Cyberduck](https://github.com/iterate-ch/cyberduck)** (`https://github.com/iterate-ch/cyberduck`). Because Cyberduck does not ship an official Linux desktop GUI, Duckling was built from scratch in Rust to bring a simpler, faster, low-footprint remote file browser to Linux desktops.

Duckling is an **independent open-source project** and is not affiliated with, endorsed by, or derived from the Cyberduck codebase (iterate GmbH). It does, however, support importing and exporting standard `.duck` (XML plist) bookmark files for convenience.

This project was generated using the **[Antigravity](https://antigravity.google/)** AI development tool.

## Features

- **Clean single-pane desktop UI** — top toolbar with icon labels (*Open Connection*, *Bookmarks*, *Action*, *Refresh*, *Edit*, *Upload*, *Download*, *New Folder*, *Logs*, *Transfers*), drop-down connection sheet with inline **Test** connection check, live URL preview, and automatic Light / Dark theme
- **Native Rust SFTP backend** — password authentication, SSH private keys (`ed25519`, `ecdsa`, `rsa-sha2-256` with passphrase), automatic `~/.ssh/id_*` discovery, and dedicated transfer channels so browsing stays responsive during uploads/downloads
- **Native Rust FTP & FTPS (Explicit AUTH TLS)** — powered by `rustls` (no host OpenSSL version mismatches), passive mode with NAT workaround, anonymous login, and optional self-signed certificate acceptance
- **Amazon S3 or compatible (Object Storage)** — built-in presets for AWS S3 and S3 Custom Endpoint (Cloudflare R2, MinIO, Garage, Ceph, etc., auto-detected when editing bookmarks); browse all buckets or a specific bucket, optional Path-Style addressing, clear S3 XML error reporting, proxy/HTTP2-safe `DELETE` & rename operations, and 1-click **presigned S3 URL** generation
- **Azure Blob (Object Storage)** — pure-Rust Azure Blob REST client supporting both **Access Key (SharedKey)** and **SAS Token** authentication, container & virtual-folder browsing, streaming downloads, chunked `PutBlock` uploads (> 64 MiB), server-side rename, and 1-click **Shared SAS URL (1h)** generation
- **Quick Connect bar** — jump directly to `sftp://user@host:22/path`, `ftp://host`, `ftps://...`, `s3://endpoint/bucket`, or `azure://account.blob.core.windows.net/container`
- **Cyberduck `.duck` bookmark compatibility** — import and export standard `.duck` XML plist bookmarks (including S3 Path-Style via Cyberduck's `Custom` → `s3.bucket.virtualhost.disable` property, never exporting passwords) alongside local JSON bookmarks (`~/.config/duckling/bookmarks.json`)
- **Activity Log drawer & persistent log file** — live side drawer (*Logs*, `Ctrl+L`) with unread error badge, color-coded entries, quick *File* / *Copy* / *Clear* buttons, and persistent rotating log file (`~/.config/duckling/duckling.log`, `0600`, auto-rotated at 2 MiB, never logging secrets or presigned tokens)
- **Async transfer queue & Drag-and-Drop** — concurrent file and recursive folder transfers with live byte progress, transfer speed, and instant cancellation
- **Live Edit (*Edit With External Editor*)** — downloads a remote file to a temp folder, opens it in your Linux default editor, watches for saves, and automatically re-uploads changes
- **Tiny standalone AppImage (~6 MB)** — Gear Lever ready, with zero Node.js or Java runtime overhead
- **Security-first design** — passwords, S3 secret keys, and SSH passphrases are stored in the Linux system keyring (GNOME Keyring / KWallet via `secret-tool`) with an automatic **AES-256-GCM encrypted local vault fallback** (`~/.config/duckling/secrets.enc`) and never written in plaintext to `bookmarks.json`; sensitive files are created directly with `0600` permissions (no TOCTOU window), SSH host keys are verified with TOFU (`known_hosts`), downloads/folder operations guard against path traversal, and Live Edit temp files use owner-only (`0600`) permissions with automatic cleanup

## Modular Architecture

The application embeds its lightweight webview UI directly into a single stripped Rust binary (`tao` + `wry` + `tokio`):

- `src/main.rs` — Window lifecycle (`tao`), WebKitGTK view (`wry`), custom `app://` asset protocol, native file dialogs (`rfd`), drag-and-drop, and async JSON-RPC bridge
- `src/models.rs` — Shared data models (`ConnectionProfile`, `Protocol`, `RemoteEntry`, `TransferItem`, `LiveEditItem`) and remote path helpers
- `src/protocols/mod.rs` — Unified async `StorageClient` trait and connection factory
- `src/protocols/sftp.rs` — Pure-Rust async SFTP backend (`russh` + `russh-sftp`)
- `src/protocols/ftp.rs` — FTP and Explicit FTPS backend (`suppaftp` + `rustls`)
- `src/protocols/s3.rs` — S3 & S3-compatible backend (`rust-s3` + `rustls`) with bucket listing, streaming transfers, and presigned URLs
- `src/protocols/azure.rs` — Pure-Rust Azure Blob Storage REST backend (`hyper` + `rustls`) with SharedKey & SAS Token auth, chunked uploads, and SAS URL generation
- `src/bookmarks.rs` — Persistent bookmark store (`0600` atomic writes), Quick Connect URL parser, and `.duck` XML plist importer/exporter
- `src/keyring.rs` — Credential storage using Linux system keyring (`secret-tool`) with automatic AES-256-GCM encrypted local vault fallback (`~/.config/duckling/secrets.enc`)
- `src/logger.rs` — Session activity ring buffer, real-time UI log emitter, and rotating persistent log file (`~/.config/duckling/duckling.log`)
- `src/state.rs` — Session manager, concurrent recursive transfer queue, and Live Edit file watcher
- `ui/` — Embedded single-pane interface (`index.html`, `styles.css`, `app.js`)
- `packaging/` & `scripts/` — Freedesktop `.desktop`, AppStream metainfo, Flathub-ready Flatpak manifest (`packaging/flatpak/`), offline `cargo-sources.json` generator, and AppImage/Flatpak build scripts

### Keyboard Shortcuts

| Shortcut          | Action                       |
| ----------------- | ---------------------------- |
| `Ctrl+O`          | Open Connection sheet        |
| `Ctrl+B`          | Toggle Bookmarks / Browser   |
| `Ctrl+F`          | Filter bookmarks or files    |
| `Ctrl+L`          | Toggle Activity Log drawer   |
| `Enter`           | Open folder or download file |
| `Backspace`       | Go to parent folder          |
| `F5` / `Ctrl+R`   | Refresh current folder       |
| `F2`              | Rename selected item         |
| `Del`             | Delete selected item         |
| `Esc`             | Close modal or context menu  |

---

## 1. System Build Dependencies (Debian / Ubuntu)

Install the Rust toolchain and native WebKitGTK / GTK3 development packages once before compiling:

```bash
sudo apt update
sudo apt install -y \
  libwebkit2gtk-4.1-dev \
  libgtk-3-dev \
  build-essential \
  pkg-config \
  librsvg2-bin \
  appstream
```

---

## 2. Development & Run from Source

```bash
cargo test                  # Run unit tests (.duck plist, Quick Connect, Azure Blob, secret stripping & AES-GCM vault)
cargo run                   # Launch Duckling in development mode
cargo build --release       # Build optimized release binary at target/release/duckling
```

---

## 3. Packaging: Linux Flatpak (Flathub-ready)

### One-time Flatpak SDK setup

```bash
flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
flatpak install --user flathub org.flatpak.Builder org.gnome.Sdk//51 org.freedesktop.Sdk.Extension.rust-stable//26.08
```

### Build and install locally

```bash
./scripts/build-flatpak.sh
```

This regenerates `packaging/flatpak/cargo-sources.json` from `Cargo.lock`, validates the AppStream metainfo (`appstreamcli validate --pedantic`), builds the Flatpak offline inside `org.flatpak.Builder`, runs `flatpak-builder-lint`, and exports `Duckling-x86_64.flatpak`.

Install and run the generated bundle:

```bash
flatpak install --user Duckling-x86_64.flatpak
flatpak run io.github.carloaugx.duckling
```

Or pass `INSTALL_LOCAL=1 ./scripts/build-flatpak.sh` to build and install in one step.

### Submitting to Flathub

The Flathub submission manifest is located at `packaging/flatpak/io.github.carloaugx.duckling.yml` together with `packaging/flatpak/cargo-sources.json`. Before opening a PR on `flathub/flathub`, tag a new GitHub release containing the updated `packaging/` files and update `tag` and `commit` in `packaging/flatpak/io.github.carloaugx.duckling.yml`.

---

## 4. Packaging: Linux AppImage

### Build with the helper script (Recommended with Gear Lever)

```bash
./scripts/build-appimage.sh
```

Produces `Duckling-x86_64.AppImage` in the repository root.

1. Make it executable and run it directly:
   ```bash
   chmod +x Duckling-x86_64.AppImage
   ./Duckling-x86_64.AppImage
   ```
2. Or open the `.AppImage` with **Gear Lever** (*Right-click → Open With → Gear Lever*) and click **Move to the app menu** — it will appear in your launcher as **Duckling**.

> **Tip (Wayland / Nvidia):** `AppRun` automatically sets `WEBKIT_DISABLE_DMABUF_RENDERER=1` when unset to prevent WebKitGTK rendering glitches across Wayland/Nvidia setups.

---

## Note on Scope vs Cyberduck

Duckling intentionally stays smaller and simpler than Cyberduck. It focuses on the core everyday server & object-storage protocols (**SFTP, FTP, FTPS, Amazon S3 & S3-compatible providers, Azure Blob Storage**), fast native startup, and essential workflows (*Bookmarks*, *Quick Connect*, *Transfer Queue*, *Live Edit*, *Activity Log*). Enterprise cloud integrations from Cyberduck (such as Google Drive, Dropbox, OneDrive OAuth flows, or Cryptomator vaults) are outside the current scope.

## License

MIT — see [LICENSE](LICENSE).
