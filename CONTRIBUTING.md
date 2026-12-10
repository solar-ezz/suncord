# Contributing

Read [AGENTS.md](AGENTS.md) before changing code. It maps the crates, the build and debug loops, and the signing, privacy and style rules. For bug reports and questions, see [Help and contributing](README.md#help-and-contributing) in the README.

## Where changes land

Open a pull request against [Suncord on GitHub](https://github.com/solar-ezz/suncord/pulls). Follow the upstream review process when sending a change to the [original project](https://github.com/sunbird-tools/sunbird).

## Prerelease

Changes can be tested on the `prerelease` branch before they reach `main`. Maintainers push it to GitHub. Each push is built, its site archive is attached to the rolling `prerelease-build` GitHub release, and the site then serves it on the prerelease update channel. Merge changes into `main` through a pull request for the next stable release.

To try prereleases, turn on Prerelease Channel in Suncord's Updater tab on desktop and restart Discord, or Update channel in Suncord's settings on Android and tap Update. If a prerelease won't start, switch back without the app: run the installer again with `--channel stable` (`curl -fsSL https://solar-ezz.github.io/suncord/plugins/suncord-linux.sh | sh -s -- --channel stable`, the same for `suncord-macos.sh`), or on Windows run `%LOCALAPPDATA%\Suncord\suncord.exe --channel stable`.

## CI

The Nix flake defines build, test, and locator checks for Linux and macOS. The Android update workflow opens a pull request when a new build passes its checks.

## Before uploading

- Commit subjects read `area: lowercase imperative`, for example `runtime: add select settings`. A body is optional and explains why.
- Keep clippy clean on every target the change touches. AGENTS.md lists them.
- Test on a device or VM for anything that touches the bridge, hooks or UI. A clean build does not exercise them.
- Never include tokens, message content or private account details in commits, logs or screenshots.
