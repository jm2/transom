# Privacy Policy

**Last updated:** 2026-12-31  
**Applies to:** Transom (Linux, macOS, Windows, and Android)

Transom is a local Remote Desktop Protocol (RDP) client. It runs entirely on your device
and connects only to the remote desktop servers, Remote Desktop Gateways, DNS resolvers,
and Kerberos infrastructure that you configure or open. The Transom developer does not
operate servers for the application and does not receive your credentials, connection
profiles, clipboard contents, files, audio, or session data.

This document describes what data Transom stores locally, what data it transmits during
remote sessions, how optional redirections work, how long data is kept, how to delete it,
and what controls you have. For Transom's security architecture and threat model, see
[docs/security.md](docs/security.md) and [SECURITY.md](SECURITY.md).

---

## Telemetry, analytics, crash reporting and third-party processors

- **No telemetry or analytics:** Transom collects no usage analytics, telemetry,
  advertising identifiers, or diagnostics, and sends nothing to the Transom developer or
  any analytics or advertising service.
- **No accounts, cloud sync or update checks:** Transom has no developer-operated cloud
  service, does not require an account, and does not check for updates in the background.
- **No data processors:** Transom does not integrate third-party tracking SDKs or transmit
  personal information to third-party processors on behalf of the developer. The only
  external systems Transom communicates with are the remote hosts and network services
  required for the RDP sessions you initiate.
- **Diagnostic logs and crash dumps:** Diagnostic logs are written locally only (to
  `stderr` on desktop platforms, or to Android's system log with GTK's on-screen keyboard
  input logging disabled so typed keystrokes and passwords are not logged). By default,
  Transom disables core dumps on Linux and macOS (`RLIMIT_CORE = 0`) and suppresses
  Windows Error Reporting crash dumps so session passwords and memory are not written to
  disk or uploaded; you can opt in for local debugging with `TRANSOM_CORE_DUMPS=1`.
  Operating-system crash or hang mechanisms outside Transom's process control—such as
  Windows hang reports (which exclude heap memory), Android native crash tombstones
  (crashing thread stack and registers), or system crash collectors that ignore
  `RLIMIT_CORE`—are governed by your operating system's settings. Enabling verbose FreeRDP
  packet tracing (`WLOG_LEVEL=TRACE`, off by default) can write credentials to local
  console output.

---

## Local storage: connection profiles, credentials and certificates

Transom stores configuration, optional credentials, and session caches locally on your
device under your user account:

### Connection profiles

- **When stored:** Only when you explicitly save a connection. Sessions opened through
  Quick Connect, `.rdp` files, or `rdp://` links are temporary and are not saved unless
  you choose to add them.
- **What is stored:** One TOML file per saved connection (`profiles/<id>.toml`) containing
  the connection metadata you configure: display name, host, port, optional username and
  domain, optional RD Gateway host/port/username, display and scaling preferences, audio
  and clipboard settings, security and certificate policy, explicitly configured local
  device redirections (shared folder paths, serial port paths, USB vendor/product IDs,
  printer and smart-card toggles), and safe non-secret `.rdp` settings retained for
  export.
- **What is never stored in profiles:** Passwords, access tokens, and similar secret
  fields are never written to profile files or exported `.rdp` files, and are stripped
  when importing `.rdp` files.

### Saved passwords

- **Opt-in only:** **Remember Password** is **off by default** and is only available for
  saved connections (never for temporary Quick Connect, `.rdp` file, or `rdp://` link
  sessions).
- **Where stored:** Passwords are stored exclusively in the operating system's credential
  store—never in Transom's TOML files, command-line arguments, or environment variables:
  - **Windows:** Windows Credential Manager (service `io.github.jm2.Transom`).
  - **macOS:** macOS Keychain (service `io.github.jm2.Transom`).
  - **Linux:** Secret Service via `libsecret` (schema `io.github.jm2.Transom.Password`;
    uses the Secret portal inside Flatpak).
  - **Android:** App-private `SharedPreferences`, encrypted with AES-GCM using a key kept
    in Android Keystore. Cloud backup is disabled (`android:allowBackup="false"`).
    Android's device-to-device transfer may copy saved connection profiles and trusted
    certificates to a new device, but not usable passwords, because the encryption key
    stays in the old device's Keystore.

### Remembered server certificates

- **When stored:** Only when a server or RD Gateway presents a certificate not validated
  by the system certificate authorities and you explicitly choose to trust and remember
  it.
- **What is stored:** The server/gateway host, port, and certificate fingerprint in
  `known-hosts.toml` in Transom's configuration folder.

### Caches, temporary files and user-initiated exports

- **FreeRDP per-user cache:** Stored under `freerdp/` in Transom's cache folder (used by
  FreeRDP for RDS client access licences and, when printers are shared, printer settings).
- **Temporary clipboard file staging (desktop platforms):** When you paste files copied
  from a remote desktop onto your local computer, Transom downloads them into a private
  per-session staging directory under `clipboard/` in Transom's cache folder (`0700`
  permissions on Unix). This staging directory is removed automatically when the session
  ends or if a transfer is refused; after an unexpected crash, a leftover directory can
  remain on disk until removed manually or until a later session stages remote files and
  prunes leftovers more than 24 hours old. Clipboard file transfer is not used on
  Android.
- **Optional engine helper state (Windows):** When running with the optional sandboxed
  helper process (`TRANSOM_ENGINE=helper`), Transom creates per-user slot lock files under
  `%LOCALAPPDATA%\Transom\engine-slots\` and uses per-helper Windows AppContainer folders
  under `%LOCALAPPDATA%\Packages\` (profile names `io.github.jm2.Transom.Engine.<n>`) for
  FreeRDP's licence cache and temporary files.
- **Screenshots and exported `.rdp` files:** Created only when you explicitly invoke
  **Save Screenshot…** or **Export…**, written solely to the path you choose.

### Storage locations by platform

| Platform | Configuration folder (`profiles/`, `known-hosts.toml`) | Cache folder (`freerdp/`, `clipboard/`) |
|---|---|---|
| **Windows** | `%LOCALAPPDATA%\transom\` (or `$XDG_CONFIG_HOME\transom\`) | `%LOCALAPPDATA%\Microsoft\Windows\INetCache\transom\` (or `$XDG_CACHE_HOME\transom\`) |
| **macOS** | `~/Library/Application Support/transom/` (or `$XDG_CONFIG_HOME/transom/`) | `~/Library/Caches/transom/` (or `$XDG_CACHE_HOME/transom/`); icon loader cache in `~/Library/Caches/io.github.jm2.Transom/` |
| **Linux (native)** | `$XDG_CONFIG_HOME/transom/` (`~/.config/transom/`) | `$XDG_CACHE_HOME/transom/` (`~/.cache/transom/`) |
| **Linux (Flatpak)** | `~/.var/app/io.github.jm2.Transom/config/transom/` | `~/.var/app/io.github.jm2.Transom/cache/transom/` |
| **Android** | App-private internal storage (`transom/`) | App-private cache; GTK settings/CSS in `Android/data/io.github.jm2.transom/` |

---

## Remote-session data flows

When you initiate a connection, Transom communicates directly with the remote desktop
server and, if configured, the Remote Desktop Gateway you specify, using your system's
DNS resolver and (when Kerberos single sign-on is enabled) your local Kerberos ticket
cache and KDC. A remote server may also redirect your session to another host, whose TLS
certificate is verified independently (up to five redirections per session).

Connections require TLS 1.2 or later by default (including for RD Gateways) and prefer
Network Level Authentication (NLA); weaker security modes require explicit per-connection
selection or confirmation.

During an active session, Transom transmits and receives the data necessary to operate
the remote desktop:

- **Authentication data:** Username, domain, and password (or NTLM/Kerberos
  authentication exchange). When Kerberos single sign-on is used without a saved password
  and supported by FreeRDP and the server, Remote Credential Guard keeps the password off
  the remote host while allowing the server to request Kerberos ticket operations for the
  duration of the session.
- **Display and input:** Remote screen and video frames received from the server;
  keyboard, pointer, and touch input plus display layout and DPI scaling sent to the
  server.
- **Remote audio playback:** Audio output from the remote desktop is played on your local
  device by default and can be switched to **Play on Remote Computer** or **Off** per
  connection.
- **Optional redirection channels:** Clipboard, microphone, shared folders, printers,
  smart cards, serial ports, and USB devices, only as configured for that connection (see
  below).

Once transmitted to a remote server or RD Gateway you choose, session data is processed
by that server and subject to its operator's privacy and security practices.

---

## Optional clipboard and device redirection

### Clipboard

- **Defaults:** For saved connections, clipboard sharing defaults to **Both Directions**
  and can be set per connection to **Both Directions**, **Only to Remote**, **Only from
  Remote**, or **Off**. For connections opened from `.rdp` files or `rdp://` links,
  clipboard sharing is **off by default** and must be turned on in the confirmation
  dialog.
- **Safeguards:**
  - **Focus-gated:** The remote computer can read your clipboard only while the session
    window has focus (except files already offered to the remote so an in-progress paste
    can finish). Remote clipboard writes reach your local clipboard only while focused.
  - **Password-manager concealment:** Entries marked as concealed or excluded from
    clipboard monitoring/history/cloud sync by password managers are not sent to the
    remote computer on Windows (`ExcludeClipboardContentFromMonitorProcessing`,
    `CanIncludeInClipboardHistory = 0`, `CanUploadToCloudClipboard = 0`), macOS
    (`org.nspasteboard.ConcealedType` and `org.nspasteboard.TransientType`), and Linux
    (KDE's concealed-password hint). *(On Android, OS-level password-manager clipboard
    markers are not yet exposed to Transom.)*
  - **Image metadata stripping and size limits:** Local images sent to a remote desktop
    are decoded and re-encoded before transmission, stripping embedded file metadata
    (such as camera EXIF or location tags). Clipboard payloads are capped at 64 MiB each
    way, and pasted remote file batches are capped at 64 GiB.
  - **File handling:** Local folders copied to a remote session are walked without
    following symbolic links, junctions, or mount points. Clipboard file transfer is
    disabled on Android.

### Microphone

- **Off by default** on every connection (including `.rdp` files and `rdp://` links).
- Local microphone audio is captured and sent to the remote desktop only when you
  explicitly enable **Microphone** on the connection (and grant OS microphone permission
  where applicable, such as macOS and Android). On Android, microphone capture stops
  automatically whenever the window is hidden.

### Local devices (folders, printers, smart cards, serial ports, USB)

- **All off by default** and configured individually per saved connection.
- **Never enabled from `.rdp` files or `rdp://` links:** Device redirection settings in
  imported `.rdp` files are ignored and are never exported.
- **Platform scope:** Device redirection is not available on Android. On desktop
  platforms, enabling a device redirects only what you configure:
  - **Shared folders (drives):** Only the specific local folders you add are exposed to
    the remote session (read/write).
  - **Printers:** Exposes local printers so remote applications can print to them.
  - **Smart cards:** Exposes local PC/SC smart-card readers for remote authentication or
    cryptographic operations.
  - **Serial ports:** Exposes only the specific local serial ports you configure.
  - **USB devices:** Exposes only the specific USB devices you select by vendor and
    product ID (currently supported on Linux).
- In the **Flatpak**, smart cards, printers, and USB additionally require you to grant
  host socket/device access explicitly via `flatpak override`.

---

## Retention and deletion

Transom keeps all saved data solely on your local device until you delete it. Temporary
clipboard staging directories are removed when a session ends or a transfer is refused;
after an unclean exit, a leftover directory can remain until removed manually or until a
later remote file paste starts a new staging directory more than 24 hours later.

- **Forget a saved password:** Open the connection editor and click **Forget Saved
  Password**, or log in once with **Remember Password** turned off.
- **Delete a saved connection and its password:** Open the connection editor and click
  **Delete**. This removes both `profiles/<id>.toml` and the connection's saved password
  from the OS credential store.
- **Clear remembered server certificates:** Delete `known-hosts.toml` in Transom's
  configuration folder.
- **Clear all Transom data:**
  - **Windows, macOS and Linux:** Delete the configuration and cache folders listed in
    [Storage locations by platform](#storage-locations-by-platform) and remove any
    remaining `io.github.jm2.Transom` entries from Windows Credential Manager, macOS
    Keychain, or your Linux Secret Service keyring. On Windows, if you used the optional
    engine helper (`TRANSOM_ENGINE=helper`), also remove any Transom helper folders under
    `%LOCALAPPDATA%\Packages\` (`io.github.jm2.Transom.Engine.*`) and slot lock files
    under `%LOCALAPPDATA%\Transom\engine-slots\`.
  - **Android:** Clear Transom's app storage in Android Settings (which removes saved
    connection profiles, trusted certificates, encrypted passwords in app-private
    `SharedPreferences`, and the Keystore encryption key).
- **Uninstalling Transom:**
  - **Windows:** Running the uninstaller removes Transom's program files, shortcuts, and
    optional `.rdp` / `rdp://` file associations, while preserving your saved connections
    and caches under `%LOCALAPPDATA%`, saved passwords in Windows Credential Manager, and
    the empty administrator-locked `C:\ProgramData\Transom` configuration directory.
    Delete those manually if you want to remove all local data.
  - **Linux and macOS:** Removing the package or `.app` leaves user configuration, cache,
    and keyring entries in place unless removed (for Flatpak,
    `flatpak uninstall --delete-data io.github.jm2.Transom` deletes sandboxed
    configuration and cache data).
  - **Android:** Uninstalling Transom or clearing app storage in Android Settings removes
    all saved connections, trusted certificates, encrypted passwords, and the Keystore
    encryption key.

---

## User controls

You control all local storage and data sharing directly in Transom and your operating
system:

- **Per-connection settings:** Independently configure clipboard direction (or disable it),
  audio playback, microphone capture, shared folders, printers, smart cards, serial ports,
  USB devices, transport security mode, and certificate verification for each saved
  connection.
- **Untrusted file and link review:** Opening any `.rdp` file, `rdp://` link, or pasted
  link displays a confirmation dialog showing the target host and RD Gateway, with
  clipboard and microphone off by default and all device redirections blocked.
- **Credential persistence:** Decide per login whether to save a password (**Remember
  Password**, off by default), and revoke it at any time via **Forget Saved Password** or
  **Delete**.
- **Certificate verification:** Review and explicitly approve or reject unknown or changed
  TLS certificates before credentials are sent.
- **System permissions:** Revoke microphone, notification, or device-socket access at any
  time through Android App Settings, macOS Privacy & Security settings, or Flatpak
  overrides.

---

## Changes to this policy

Changes to this privacy policy are committed to this repository alongside the relevant
application changes, with the **Last updated** date at the top revised accordingly. The
full revision history is publicly visible at
<https://github.com/jm2/transom/commits/main/PRIVACY.md>.

## Contact

If you have questions about this privacy policy or how Transom handles your data, open an
issue at <https://github.com/jm2/transom/issues>. To report a security or privacy
vulnerability privately, follow [SECURITY.md](SECURITY.md).
