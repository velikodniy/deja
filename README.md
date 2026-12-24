# Deja

Deja is a DjVu viewer for macOS. Read single-page, bundled, and indirect DjVu
documents on Apple Silicon or Intel Macs.

## Download

### Homebrew

```sh
brew install --cask velikodniy/tap/deja
```

If you installed Deja with Homebrew, run
`brew upgrade --cask velikodniy/tap/deja` to update it. The tap checks for new
releases daily, so the latest download may be available on GitHub first.

### Manual download

Download the disk image (`.dmg`) or zipped app from the
[latest GitHub release](https://github.com/velikodniy/deja/releases/latest).
Both contain the same universal app. Open the disk image or unzip the archive,
then move Deja to Applications.

Release builds are currently unsigned and not notarized, so macOS Gatekeeper may
block opening them. Only override the warning in System Settings → Privacy & Security
if you trust the downloaded build.

## Using Deja

- **Open:** choose Deja from Finder’s Open With menu, drag a `.djvu` or `.djv`
  file onto the window, click the folder button, or press `⌘O`.
- **Read:** scroll, or use the arrow keys, Space, and Page Up / Page Down.
- **Zoom:** pinch the trackpad or use `Ctrl`/`⌘`-scroll to zoom around the pointer.
  Toolbar buttons and `⌘=` / `⌘-` zoom around the centre of the document viewing area.
- **Fit:** choose Fit Width or Fit Page in the toolbar or View menu.
- **Jump to a page:** press `⌘G` or click the page number, type a page number,
  and press Return. Use `Home` / `End` for the first or last page.

At 100% zoom (`⌘0`), pages appear at their original printed size.
Zoom anchoring stops at document edges; pages narrower than the viewing area stay centred.

For an indirect DjVu document, open the index file and keep its component files
with it. If a component is missing, Deja reports its filename.

## Development

### Prerequisites

- macOS with Xcode Command Line Tools (`xcode-select --install`).
- Node.js 22 LTS (22.12 or later) or 24 LTS, with npm.
- [Rust](https://rustup.rs/) 1.88 or later, with Cargo.

### Run locally

From the repository root:

```sh
npm ci
npm run tauri dev
```

This starts the Vite development server and opens the native app with hot reload
for frontend changes.

### Build the app

```sh
npm run tauri build
```

This builds the frontend and Rust backend in release mode, then creates
`src-tauri/target/release/bundle/macos/Deja.app`.

To check and build only the frontend, run `npm run build`. To run the Rust backend
tests, run `cargo test --locked --manifest-path src-tauri/Cargo.toml`.

To generate a 12-page sample `.djvu` document for local testing:

```sh
cargo run --manifest-path src-tauri/Cargo.toml --example make_sample -- sample.djvu
```

### Releases

The `Release macOS` workflow tests the Rust backend, builds the frontend and
universal macOS app, and publishes `.dmg` and `.app.zip` assets to a GitHub Release
when a `v*` tag is pushed. No Windows or Linux binaries are built.

Before tagging, update the version in `package.json`, `package-lock.json`,
`src-tauri/Cargo.toml`, `src-tauri/Cargo.lock`, and `src-tauri/tauri.conf.json`
to match the release. Commit those changes, then push a tag, for example:

```sh
git tag v0.1.0
git push origin main
git push origin v0.1.0
```

The workflow can also be run manually from GitHub Actions to verify a build
without publishing a release, even when targeting an existing tag. Download those
binaries from the run's `macos-universal` artifact.

The Homebrew tap checks GitHub Releases daily and updates the Deja cask when
a new version is available. To update it sooner, run
[Update Deja Cask](https://github.com/velikodniy/homebrew-tap/actions/workflows/update-deja.yml)
manually in the tap repository.

Signing and notarization are not configured; the workflow does not require Apple
developer credentials.
