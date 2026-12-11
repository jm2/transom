# Security policy

## Reporting a vulnerability

Please report security problems privately, through GitHub's private vulnerability
reporting: the repository's **Security** tab, **Report a vulnerability**
(<https://github.com/jm2/transom/security/advisories/new>). If that isn't available,
open an issue that asks for a private contact, without details of the problem.

Include the Transom version and package (Flatpak, AppImage, .deb, …), what an attacker
needs (a server you connect to, a file or link you open, a position on the network),
and how to reproduce it. A problem in FreeRDP, FFmpeg or another library is welcome
too: Transom will help get it to that project and ship the fix.

## Supported versions

The latest release. Fixes ship as a new release.

## Bundled libraries

The AppImage, macOS and Windows packages contain their own FreeRDP, FFmpeg, OpenSSL
and other libraries, and the Flatpak builds FreeRDP from a pinned source, so none of
them gets your distribution's security updates. The AppImage builds FreeRDP from the
same pinned source as the Flatpak and takes the rest from Debian 13; the macOS and
Windows packages take theirs from Homebrew and MSYS2. The Android packages build that
FreeRDP too, and OpenSSL, GTK and the rest from pinned sources (no FFmpeg). When FreeRDP, FFmpeg, OpenSSL
or another library that handles what a server sends publishes a security fix, Transom
rebuilds and releases these packages. The daily
[Bundled libraries](.github/workflows/bundled-libraries.yml) workflow opens an issue
when their versions move. The .deb, .rpm and Arch packages use the system's libraries
and get fixes from the distribution; they require FreeRDP 3.33.1 or later, as older
releases have known security problems a server can exploit (on Debian 13, the .deb
takes it from trixie-backports).

The Android packages check server certificates against the CA certificates that come
with Android, not those a user or a device administrator added, and carry OpenSSL's
legacy provider too.

The macOS and Windows packages also carry Mozilla's CA certificates (as Homebrew and
MSYS2 ship them), which FreeRDP checks server certificates against by default, and
OpenSSL's legacy provider (MD4 and RC4, for RDP licensing and NTLM). The macOS package
also has its own OpenSSL configuration (empty), which OpenSSL reads rather than files
in Homebrew's prefix; the Windows package has none, and OpenSSL looks for one only in
the install folder. Environment variables you set still win (on macOS, set them with
`launchctl setenv`): `SSL_CERT_FILE` replaces the bundled certificates, for example to
trust only an organisation's CA, while `SSL_CERT_DIR` adds a directory of certificates
to them (prepared with `openssl rehash`, which OpenSSL needs to find them); on Windows `OPENSSL_CONF` and `OPENSSL_MODULES` are honoured too.

The Rust crates Transom builds are checked against the RustSec advisory database: CI
checks the tree on every pull request and push to `main`, and the
[Rust advisories](.github/workflows/advisories.yml) workflow checks both main's and the
latest release's `Cargo.lock` daily (and when run by hand). Crates that run code at build
time (build scripts, proc-macros) are on an allow-list (`deny.toml`,
`scripts/build-time-crates.py`). Build containers are pinned by digest, and upstream
source tarballs are checked against their projects' signing keys before their pins move
(`scripts/verify-upstream.sh`).

## Verifying a download

The Android packages are signed with the project's own key, and Android installs an
update only if it has the same one. The other packages aren't signed yet: no Developer ID or notarisation for macOS (the app is
signed ad hoc, so macOS asks before its first launch), no Authenticode signature for
Windows (SmartScreen may warn), no GPG signature for the `.deb`, `.rpm` or Arch packages,
and no Flatpak repository. What each release has for all of them is a `SHA256SUMS.txt` over its
exact assets and GitHub build provenance for each asset, which ties it to the release
workflow, the release tag and its commit. Check a download against both, with the
[GitHub CLI](https://cli.github.com/) (`gh`), setting `f` to the file you downloaded.
On Linux or macOS, in bash or zsh (on macOS, `shasum -a 256` in place of `sha256sum`):

```sh
f=transom-macos-aarch64.dmg
sha256sum --check --ignore-missing SHA256SUMS.txt &&
commit="$(gh api repos/jm2/transom/commits/vX.Y.Z --jq .sha)" && [ -n "$commit" ] &&
gh attestation verify "$f" --repo jm2/transom \
    --signer-workflow jm2/transom/.github/workflows/release.yml \
    --source-ref refs/tags/vX.Y.Z --source-digest "$commit" \
    --deny-self-hosted-runners
```

On Windows, in PowerShell:

```powershell
$f = 'transom-windows-x86_64-setup.exe'
$line = '{0}  {1}' -f (Get-FileHash $f -Algorithm SHA256).Hash.ToLower(), $f
if ((Get-Content SHA256SUMS.txt) -notcontains $line) { throw "$f doesn't match SHA256SUMS.txt" }
$commit = gh api repos/jm2/transom/commits/vX.Y.Z --jq .sha
if ($commit) {
    gh attestation verify $f --repo jm2/transom `
        --signer-workflow jm2/transom/.github/workflows/release.yml `
        --source-ref refs/tags/vX.Y.Z --source-digest $commit `
        --deny-self-hosted-runners
    if ($LASTEXITCODE -ne 0) { throw "the provenance of $f doesn't verify" }
} else { throw "couldn't look up the commit of vX.Y.Z" }
```

Both stop if the tag's commit can't be looked up: `gh` doesn't check an empty
`--source-digest`.

A `SHA256SUMS.txt` downloaded from the same page only proves the download wasn't
damaged; the attestation, checked by `gh` against GitHub's signing service, is what
shows that Transom's release workflow built the file from that tag.

v0.1.3 and earlier were built by a run on `main`, and their provenance records the
commit `main` was at when the release ran (for v0.1.2, a later one than its tag's), not
the tag. For those, leave out `--source-digest` and use `--source-ref refs/heads/main`:
that shows Transom's release workflow built the file, in a run on `main`, but not that
it was built from the tag.

The Flatpak is a single-file bundle, not a repository: `flatpak update` updates its
GNOME runtime but never Transom itself. Install each new release's bundle to update
(watch the repository's releases to hear of them). The AppImage, the macOS, Windows
and Android packages and the `.deb`, `.rpm` and Arch files don't update themselves either.

## Security model

[docs/security.md](docs/security.md) describes what Transom protects, how, and where
it doesn't yet: the RDP engine runs inside Transom's process, and only the Flatpak's
and Android's sandboxes contain it ([#18](https://github.com/jm2/transom/issues/18)).
