# Security

What Transom protects, from whom, and where it falls short. Report problems as
[SECURITY.md](../SECURITY.md) describes.

## What it defends against

- **Rogue `.rdp` files and `rdp://` links**, a real phishing technique: a file can name
  any server, and ask for your drives, smart cards or clipboard.
- **An attacker on the network** who wants to impersonate a server or read the session.
- **A hostile or compromised server**, which controls everything the RDP engine parses.

## Files and links

- Opening a file or link asks before connecting, and shows where it goes (and through
  which RD Gateway). So does a link pasted into Quick Connect. The names it shows leave
  out control, format (bidi among them) and other invisible characters, and line and
  paragraph separators, which could make them read as something else or add lines of
  their own; lines of a file or link that contain such characters are ignored.
- `.rdp` files are read only up to 1 MiB, without blocking the window.
- On Windows, the file and link handlers pass the file or link after `--`, so it can't
  add command-line options such as `--password-file`, and only the first argument
  after `--` is opened: a link with quotes in it, which a careless launcher splits into
  several arguments, can't add files to open, such as one on another computer's share
  (reading it would send that computer your Windows sign-in response).
- Such connections share neither the clipboard nor the microphone unless you turn them
  on in that dialog, and never devices: the settings that grant local resources
  (`drivestoredirect`, `redirectsmartcards`, `usbdevicestoredirect`, …) are not taken
  from a file, and not written to an exported one.
- Connections from files and links require Network Level Authentication (NLA): the
  server must prove it knows your password before it receives it. A server without
  NLA can be reached by adding it as a connection and choosing TLS.
- A file can't turn off certificate checks. An RD Gateway the file names gets your
  credentials only when the file asks for that, and the dialog says so. (It signs you
  in with NTLM or Kerberos, so it doesn't receive the password itself.)
- Computer and gateway names, from a file, a link, a server's redirection or the
  connection editor, must be ASCII host names or IP addresses in the usual form (FreeRDP
  reads some other strings as local socket paths or open file descriptors). The
  shorthands the system resolver also reads as addresses (`2130706433` or `0x7f.1` for
  127.0.0.1, `10.1` for 10.0.0.1) are refused, as the dialog would show one address and
  Transom connect to another; so are raw Unicode names, which can mix lookalike letters
  from different scripts. Type an international name in its `xn--` form. Saved
  connections are checked when they connect: one saved with such a name before is
  refused, and marked in the editor for you to correct.
- Passwords and access tokens in a file (`password`, `gatewayaccesstoken`, …) are
  neither kept nor exported, and neither are settings that change where mstsc would
  connect or what it would run there without showing it (`alternate full address`,
  RemoteApp programs).

## Certificates and credentials

- Certificates are checked against the system's certificate authorities. Any other
  certificate needs your decision, which you can have Transom remember. The prompt's
  default and close actions cancel: it can appear in the middle of a session (after a
  redirection, or through an RD Gateway) while you're typing, so remembering a
  certificate takes a click, not Enter. A remembered certificate that changes is
  refused unless you explicitly accept it, and accepting is styled as the dangerous
  choice. A server that redirects the connection to another computer can't vouch for
  that computer's certificate; it's checked like any other. A connection follows at
  most five redirections and ends at the sixth, so two servers (or one redirecting to
  itself) can't keep Transom connecting forever. The session's tab names the computer
  it was redirected to, and the connection it came from (the name only if it is a host
  name or address, like any name from a file or link).
- Remembered certificates are kept in `known-hosts.toml` in Transom's configuration
  folder, which Transom windows and processes share without dropping each other's
  entries (each change re-reads the file). If it can't be used at startup, Transom says
  so, as a server you trusted would then get the first-visit prompt instead of the
  changed-certificate warning: a damaged file is moved aside, to
  `known-hosts.toml.broken-` and the date (never over an earlier copy), and a new list
  started; a file it can't read is left as it is, and nothing is remembered until
  Transom restarts with it readable. An entry whose fingerprint it can't read is kept,
  and counts as a different certificate.
- A saved or entered password is sent only with NLA, unless the connection's security
  is set to TLS Only or Allow Legacy RDP Security. When a server declines NLA, Transom
  asks first and says why: a server, or someone impersonating it, can decline it to
  have the password sent directly. That holds for every attempt in a session: when
  FreeRDP connects again by itself (after a connection lost while connecting, or a
  server redirection), a password given for NLA earlier doesn't go without it. Legacy
  RDP security has no certificate at all, so anyone on the network can read a
  connection that allows it.
- NLA keeps the password from a server that can't prove it knows it, but with NTLM,
  whoever completes the TLS handshake (after you accept its certificate) still gets an
  NTLMv2 response computed from the password: enough to try guessing a weak password
  offline, or to relay to another service that accepts NTLM without signing. The same
  goes for an RD Gateway. So an unexpected certificate matters even with NLA, and
  Kerberos, where you can use it, avoids this.
- A Kerberos connection without a saved password uses Remote Credential Guard where
  FreeRDP supports it: your password never reaches the server, but for as long as the
  session lasts the server can ask your computer to use your Kerberos ticket on your
  behalf (MS-RDPEAR), so a compromised server can act as you on the network during the
  session. If the server refuses it, Transom says so and connects without it.
- Connections require TLS 1.2 or later (and OpenSSL security level 2), for the RD
  Gateway too.
- Passwords go to the system keyring (Secret Service, Keychain or Credential Manager; on
  Android, Transom's own storage, encrypted with a key that Android's Keystore holds)
  only when you ask: Remember Password is off by default, and logging in with it off
  forgets a saved one, as does Forget Saved Password in the connection editor. They are
  never passed on a command line or in the environment. On Linux, Transom reads a saved
  password from libsecret as bytes, which libsecret keeps in memory it locks into RAM
  and zeroes when freed (where it can lock memory at all), and copies it once, into a
  `secrecy` secret, zeroed when dropped. Saving one still leaves one copy that isn't
  zeroed, made on the way into libsecret; GLib's conversion of the string can't be
  avoided without unsafe code in the app.
- Transom turns off core dumps, which would hold the session's password
  (`TRANSOM_CORE_DUMPS=1` keeps them, for debugging). On Linux and macOS it does so with
  the core size limit, which systemd-coredump honours; a crash collector that ignores
  the limit can still keep a dump. (Making the process non-dumpable would stop those
  too, but xdg-desktop-portal then refuses the app's requests outside Flatpak.) On
  Windows it sets its error mode so that a crash doesn't start Windows Error Reporting,
  which would otherwise keep a report, and a dump wherever an administrator's
  `LocalDumps` setting asks; when Transom stops responding and you close it, Windows
  reports that from outside the process, and the report leaves out its heap. The
  setting ends with Transom: nothing is written to the registry. On Android, a crash
  report (tombstone) holds the crashing thread's stack and registers, not the whole
  memory.
- FreeRDP keeps the passwords it is given in its settings, and in a copy it starts each
  server redirection from. Transom clears both (FreeRDP zeroes them as it frees them)
  once FreeRDP is done with them: the RD Gateway's once the tunnel is open, and the
  server's once the server has signed you in (the client has confirmed its
  capabilities; NLA and, without NLA, the logon information that carries the password
  are done). When FreeRDP needs one again, for a redirection, a reconnection, or RPC
  over HTTP signing in to the gateway again on a new channel, it asks Transom, which
  gives it the session's own copy (kept as a `secrecy` secret, zeroed when the session
  ends) or asks you. FreeRDP's NLA state still holds a copy of the server credentials
  until the session ends or FreeRDP connects again, and Transom can't reach it. An
  empty password (Kerberos single sign-on: use the ticket) stays.
- FreeRDP's packet traces (`WLOG_LEVEL=TRACE`) include the password: don't enable them
  for a connection you care about.
- The remote computer can read your clipboard only while the session has focus (in
  multi-monitor mode, any of its windows), and only what was offered to it: what you
  copy in other apps is offered when you come back to the session, not before. The
  one exception is the files of a copy you offered: the remote can go on reading
  those while you work elsewhere, so that a paste in progress finishes, but not files
  you copied later. Its copies reach your clipboard only while the session has focus,
  too.
- Entries a password manager marks as concealed are neither offered nor sent to the
  remote computer, including one copied while the remote is reading the clipboard.
  Transom recognises KDE's marker on Linux, and on macOS the concealed and transient
  markers, which it reads from the pasteboard itself. On Windows it recognises
  `ExcludeClipboardContentFromMonitorProcessing`, and `CanIncludeInClipboardHistory` or
  `CanUploadToCloudClipboard` set to 0 (kept out of the clipboard history or the cloud
  clipboard); a marker whose value can't be read counts as 0. GDK reports a change on
  Windows only once its main loop gets to it, so Transom also asks Windows: the
  clipboard's sequence number shows a copy GDK hasn't reported yet (until it does, the
  remote's requests are refused) or one made during a read (which isn't sent), and the
  markers are looked for on the clipboard itself too.
- On Android, password managers' markers aren't recognised yet, and a copy made while
  the remote is reading the clipboard can slip through to it.
- Clipboard content is limited to 64 MiB each way, and images are checked by the size
  their header gives before anything decodes them: a small file can declare a huge
  image; so images from other applications are read only as PNG, JPEG, TIFF or BMP,
  whose headers Transom reads, and BMP, in the 24- and 32-bit forms Windows produces,
  is decoded by Transom's own code. An image you
  copy is decoded and encoded again before the
  remote computer gets it, so the file's metadata (comments, where a photo was taken)
  isn't sent. The remote computer's files are pasted only if they fit: at most 64 GiB
  at once, leaving 1 GiB free on the disk they're staged on when the paste starts
  (free space is checked once, so other programs writing meanwhile can still use it
  up; if the system can't tell how much space is free there, only the 64 GiB limit
  applies). A paste refused partway, because the server gave a file's size only when
  asked, has what it wrote deleted (a warning is logged if that fails). They're pasted
  only under names that are
  safe on Windows too: no device names (`CON`, `COM1`, `COM¹`, `CONIN$`, …) and no names
  ending in a dot or a space, which Windows ignores. When it reads your files, it gets
  at most four reads at a time, however many it asks for.
- Folders you copy are walked through folder handles, without following symbolic links
  (on Windows, junctions and mount points too): a folder swapped for a link during the
  walk isn't followed, and a file is read only while it is the one offered (device and
  inode on Linux and macOS; volume and file ID on Windows, where a folder is also held
  during the walk so that it can't be renamed). On FAT and exFAT drives that ID is a
  number a new file can be given once the old one is deleted.

## FreeRDP's machine-wide settings

FreeRDP reads settings for every account on the computer from a system configuration
folder, and doesn't check who wrote them: `certificates.json` there can make it accept
any server's certificate before Transom checks it, and other files change any setting,
hold password hashes or name a program to run. Transom gives FreeRDP a folder of its
own, so another FreeRDP client's machine-wide settings don't apply to it, and refuses
to connect while another account could have changed that folder, saying which path is
wrong and how to fix it. It checks before each connection, and again as each attempt
starts (redirections included, and with FreeRDP 3.27 or later, FreeRDP's own retries):

- the folder and each folder on the way to it;
- each entry directly in it, and the files FreeRDP reads there by name even if Transom
  can't list the folder (FreeRDP reads nothing in subfolders other than `WinPR`, which
  is checked as a folder of its own);
- each link on the way, and each folder on the way to what it points to.

A missing folder is fine once what exists of the way to it is, and the folder it would
be in lets no other account create things: otherwise another account could create it
just after the check. Problems with the system configuration folder itself (`/etc`,
`C:\ProgramData`) or those above it only count once the folder exists: who may create
folders there is the platform's, as the table shows.

| Package | The folder | Who can change it |
|---|---|---|
| .deb, .rpm, Arch, AppImage | `/etc/Transom/FreeRDP` | root |
| Flatpak | `/app/etc/Transom/FreeRDP` | nobody (read-only) |
| macOS | `etc/Transom/FreeRDP` in the Cellar folder of the Homebrew FreeRDP the package was built with (`/opt/homebrew/Cellar/freerdp/<version>`) | root, and if Homebrew is installed, whoever installed it and every administrator |
| Windows | `C:\ProgramData\Transom\FreeRDP` | administrators, once Transom is installed for all users |
| Android | `/etc/Transom/FreeRDP` | nobody (Android's read-only system image) |

WinPR's settings are in the folder's `WinPR` subfolder. Machine-wide settings an
administrator put in FreeRDP's own folder (`/etc/FreeRDP`) no longer apply to Transom:
put them in Transom's. (Built against FreeRDP older than 3.23, which can't be given
another folder, Transom checks FreeRDP's own folders instead.)

- On Linux and macOS, the folder and everything checked must belong to root or to you,
  and neither its group nor other users may write to it (a sticky folder such as `/tmp`
  doesn't count). macOS ACLs added with `chmod +a` aren't checked.
- On Windows, they must belong to Administrators, SYSTEM, TrustedInstaller or you, and
  no other account may be allowed to change them (or, for the folders above, to replace
  what is in them). Every account can create folders in `C:\ProgramData`, and one an
  administrator makes there lets every account add files and folders to it, and to
  those made in it. So Transom refuses another account's `Transom` folder there, and an
  administrator's unless the `FreeRDP` folder in it exists and is locked down too.
  Installing Transom for all users creates `C:\ProgramData\Transom` and its
  `FreeRDP` and `WinPR` folders, owned by Administrators and changeable only by them
  and SYSTEM, and readable by Users and by ALL APPLICATION PACKAGES (so that the engine's
  helper, in its AppContainer, reads the same settings); if they already exist, it
  resets their owner and permissions, but not those of what is in them, which Transom
  still refuses if another account put it there. Uninstalling leaves the folders. An
  install for the current user only, or the zip, can't do this: there, another account
  can create `C:\ProgramData\Transom` or the folders in it, and Transom then refuses to
  connect until it's deleted. The helper can't read the permissions of `C:\` and
  `C:\ProgramData` from its AppContainer, so it takes those two as they are and Transom
  checks the whole way before it starts the helper; it checks the folders themselves
  again, so with folders an install from before the helper existed made (not readable
  by AppContainers), its connections fail until setup is run again.
- On macOS, Homebrew's prefix belongs to whoever installed Homebrew, and its installer
  lets every administrator change what is in its `Cellar` folder. So where Homebrew is
  installed, Transom refuses the folder if it exists, and whoever installed Homebrew
  can create it.
- In the Flatpak, the folder would be in the app's own read-only files, which the
  sandbox shows as belonging to an unknown user (ID 65534). Transom doesn't ship it,
  and nothing can create it there.
- Between the check and FreeRDP reading the files there is a moment in which a folder
  another account can create (on Windows without an install for all users, or on a Mac
  with another account's Homebrew) could appear and be read.
- On FreeRDP's own retries, the check comes as FreeRDP starts to contact the server and
  can't stop that: a refused retry may still connect and send its first request (which
  names the user), but stops before TLS, so before FreeRDP reads anything there.

## Devices

Folders, printers, smart cards, serial ports and USB devices are off by default, and
each connection lists its own. In the Flatpak, smart cards, printers and USB need a
permission you grant once, then restart Transom. For smart cards and printers, Transom
names the command when a connection shares them; USB has its own setup
([usb.md](usb.md)):

```sh
flatpak override --user --socket=pcsc io.github.jm2.Transom     # smart cards
flatpak override --user --socket=cups io.github.jm2.Transom     # printers
flatpak override --user --device=all io.github.jm2.Transom      # USB (docs/usb.md)
```

These permissions apply to every connection, not just the one that asked.

## Where the RDP engine runs: the main limitation

FreeRDP (the protocol, its codecs and every channel: clipboard, drives, printers,
smart cards, USB, audio), FFmpeg's H.264 decoder and VA-API decoding run on a thread
inside the Transom process. So does GTK, though little of what a server sends reaches
its parsers: a PNG a server puts on the clipboard is passed undecoded to the
application you paste it into (bitmaps are converted by Transom's own Rust code), and
reaches GDK's PNG loader (libpng) only when another session's server asks for it, after
its size is checked. A memory-safety bug a server can trigger in any of them runs with
Transom's privileges, next to your saved passwords and certificate trust. The first
time hardware H.264 decoding fails (VA-API can't decode what the server sent, or a
decoder can't be created), no new hardware decoder is created for the rest of the
session, so a server can't run the driver's error paths again with each surface it
creates: at most once for each of the four hardware decoders a session can have.

| Package | What contains an exploited engine |
|---|---|
| Flatpak | The sandbox: no home directory or host files (folders only through the file chooser), only Transom's own secrets (the Secret portal), device sockets only when you grant them; but see [its limits](#what-the-flatpak-sandbox-doesnt-contain): in an X11 session your other windows, and always the microphone |
| Android | Android's app sandbox: no other app's data and no files of yours, only what you open in Transom; but the network (and what a VPN reaches), Transom's own saved connections, passwords and trusted certificates (which it could change, to send your next login elsewhere), your clipboard while its window has focus, and the microphone once you allow it |
| AppImage, .deb, .rpm, Arch, macOS, Windows | Nothing: it runs as you, with your keyring and files (unless you choose [the helper](#the-helpers-sandbox), below) |

This is how other Linux RDP clients (Remmina, GNOME Connections) work too. For servers
you don't control or don't trust, use the Flatpak, in a Wayland session, or Android.

**In progress: the engine in a helper process.** On Linux and macOS, with
`TRANSOM_ENGINE=helper` in its environment, Transom runs each connection's engine in its
own process, `transom-engine`, installed next to `transom` in every Linux package and
in Transom.app ([ADR 0009](decisions/0009-engine-helper.md), [ADR
0011](decisions/0011-engine-helper-macos.md) for macOS). It isn't the default yet. Before it connects,
the helper applies the sandbox described [below](#the-helpers-sandbox), with what that
connection needs: an exploit in it can't read your home folder or `$XDG_RUNTIME_DIR`,
reach the session bus, the display or your keyring through them, run programs, or trace,
read or signal your other processes. It keeps the network, what the connection shares,
and the sockets of the devices it uses and of a Kerberos ticket cache kept by KCM; with
such a socket, or on an architecture other than x86_64 and aarch64 (where it has no
seccomp filter), on a kernel before landlock ABI 9 every socket with a path that you can
connect to stays reachable, the session bus among them (abstract sockets outside the
sandbox don't, from ABI 6). On a kernel without landlock (before Linux 5.13) the rules
for files don't apply, and the helper logs a warning; if the sandbox can't be applied at
all, the connection fails. The helper also means that a crash in the engine ends that
connection with an error instead of closing Transom, and that everything the helper
sends is size-checked before Transom acts on it. H.264 is decoded as without the
helper, on the GPU where VA-API works, and the decoded frames reach Transom without a
copy. A connection that shares USB devices shares those attached when it connects: one
plugged in, or unplugged and plugged back in, during the session is shared from the
next connection on ([usb.md](usb.md#with-the-engine-helper)). On macOS the helper applies
a Seatbelt profile instead ([below](#the-helpers-sandbox-on-macos)), and connections that
share USB devices, record from the microphone or share smart cards keep their engine in
Transom's process. On Windows the helper, `transom-engine.exe` next to `transom.exe`,
runs in an AppContainer of its own ([below](#the-helpers-sandbox-on-windows), [ADR
0010](decisions/0010-engine-helper-windows.md)), which hasn't yet run a session on
Windows itself; connections that share USB devices, folders, smart cards, printers or
serial ports, record from the microphone, sign in with your Kerberos tickets, or connect
to this computer (`localhost` or a loopback address) keep their engine in Transom's
process.

Next: making the helper the default on Linux, macOS and Windows: an exploited engine
would hold one session, not your account.
[#18](https://github.com/jm2/transom/issues/18) tracks the work.

Until then the Flatpak and the AppImage have no software H.264 decoder (FreeRDP's
`WITH_VIDEO_FFMPEG` is off): they use H.264 only when VA-API decoding works, and the
server sends other codecs otherwise, in the helper too. Once the helper is the default,
they will get software decoding there. This keeps out less of FFmpeg than it may seem: VA-API
decoding still runs FFmpeg's parsing of the H.264 bitstream (the sequence and picture
parameter sets and the slice headers) in Transom's process, and only the decoding
itself happens on the GPU. Software decoding would add FFmpeg's macroblock decoding,
not the whole decoder.

### What the Flatpak sandbox doesn't contain

Three of the Flatpak's permissions reach past the sandbox, and an exploited engine has
them too:

- **`--socket=fallback-x11`.** In an X11 session (not Wayland), Transom is an X client
  of your X server, and X11 doesn't separate its clients: an exploited engine could read
  the keys you type into other windows, read their contents, and send them keys and
  clicks (in a terminal, that is running commands as you). In a Wayland session this
  permission isn't used, and Wayland keeps clients apart. Use a Wayland session for
  servers you don't trust.
- **`--socket=pulseaudio`.** The sound server is shared whole, not one stream: an
  exploited engine could record from the microphone at any time, whatever the
  connection's microphone setting (that setting is enforced inside Transom, which the
  exploit controls), and play sound. Flatpak has no narrower audio permission yet.
- **`--share=ipc`.** The host's System V and POSIX IPC (shared memory, semaphores,
  message queues), which X11's shared-memory extension needs: an exploited engine could
  open segments your other programs created without restricting them to their owner. It
  matters only with the X11 fallback, and goes when that does.

Dropping the X11 fallback would make the Flatpak Wayland-only, and dropping sound would
lose remote audio and the microphone; both are kept, and documented here, until the
engine runs in its own sandboxed process (above), which won't have them.

### The helper's sandbox

On Linux, the engine's helper process applies a sandbox to itself after it has read
its session's settings and before FreeRDP starts (`crates/transom-view-sandbox`), and
nothing can undo it. An exploited engine in the helper then:

- **Can't read your files.** Landlock lets it read the system's libraries and the
  configuration FreeRDP's libraries read (name resolution, OpenSSL and the CA
  certificates, Kerberos, time zones, its own `/proc` entry) and FreeRDP's folder, and
  write only FreeRDP's licence cache (and its printers' settings, when the connection
  shares printers) and the folders the connection shares: not where FreeRDP keeps the
  certificates it would trust without asking. Not your home folder,
  `$XDG_RUNTIME_DIR`, `/tmp` or other processes' `/proc` entries, and it can't run a
  program.
- **Has only the devices its connection uses.** The serial ports it shares; the USB
  devices it shares that were attached when it connected (each one's node, its folder
  in sysfs and udev's record of it); with hardware decoding, the GPU's render node and
  the GPU's folder in sysfs. Other devices' nodes and sysfs folders stay closed; the
  folders libraries look for devices in (`/dev/dri`, `/sys/bus`, `/sys/class`,
  `/dev/bus/usb`) can be listed, not read.
- **Can't reach the session bus or the display.** A connection that uses no device
  socket and no KCM ticket cache (below) can't create a UNIX socket that could reach
  another (seccomp refuses them all
  but connected pairs of stream sockets, which reach only each other): the session bus,
  journald and syslog, the systemd user instance, the keyring and SSH agents, Wayland
  and X11 are out of reach. Landlock
  refuses abstract sockets too (Linux 6.12 and later). Its environment has no
  `DBUS_SESSION_BUS_ADDRESS`, `DISPLAY` or `WAYLAND_DISPLAY`.
- **Can't touch your other processes.** Tracing them, reading or writing their memory
  and taking their descriptors fail (`ptrace`, `process_vm_readv`, `pidfd_getfd`). It
  isn't dumpable, so your other processes can't read its memory either. From Linux 6.12
  it can't signal processes outside its sandbox.
- **Has fewer ways into the kernel.** Seccomp refuses namespaces and mounts, `bpf`,
  `perf_event_open`, `userfaultfd`, io_uring, the kernel keyring (unless a Kerberos
  ticket may be kept there, below), kernel modules and
  kexec, System V IPC and POSIX message queues, typing into a terminal (`TIOCSTI`) and
  turning off address randomisation. A system call from another architecture's table
  (x32, 32-bit x86 or Arm) kills it. It can't accept connections: `listen` is refused,
  and so is binding a TCP port (landlock, Linux 6.7 and later). It runs with
  `no_new_privs`, no capabilities, and none of the descriptors it inherited except its
  connection to Transom.

The helper's `--sandbox-selftest` mode applies the same sandbox and tries what it must
refuse; `scripts/sandbox-check.py` runs it with a fake home folder and session bus.

What an exploited engine still has:

- **The network:** any host and port over TCP and UDP, your local network included. A
  session needs the server, an RD Gateway, DNS and a Kerberos KDC, and a server may
  redirect it to another.
- **Everything of its session:** the password or Kerberos ticket, the server's screen
  and clipboard, the shared folders (read and write), the devices the connection uses,
  and its connection to Transom (what arrives on it from the helper is untrusted).
- **Every UNIX socket with a path, when a device or the ticket cache needs one, before
  landlock ABI 9** (kernels after 6.18). A connection that uses a smart card (pcscd), a printer
  (CUPS), sound (PulseAudio) or a Kerberos ticket cache kept by KCM (sssd-kcm's socket,
  as Fedora and RHEL set up) must be allowed to create UNIX sockets, and before ABI 9
  landlock can't limit which socket with a path it connects to (abstract sockets
  outside the sandbox stay out of reach from ABI 6): the session bus and the systemd
  user instance can then be reached, and through them programs can be started outside
  the sandbox. From ABI 9 only the connection's own device sockets connect.
- **The microphone,** with sound: the sound server is shared whole, as in the Flatpak.
- **The GPU's kernel driver,** with hardware decoding: a render node has no display or
  mode setting, but the driver's ioctls are a large part of the kernel to reach. The
  shared USB devices take whatever it sends them, as they would from the server.
- **The kernel keyring,** when the Kerberos ticket may be kept there: `keyctl`,
  `add_key` and `request_key` are then allowed for any keyring, so the helper reaches
  the session keyring, its user's user and persistent keyrings, and any key whose
  permissions let it, other credentials than the ticket included. A Kerberos connection
  gets the ticket cache `KRB5CCNAME` names, or without it the default krb5.conf names
  (`default_ccache_name`, includes followed); the keyring when that is a `KEYRING:`
  cache. If that name follows a final `[libdefaults]*` in the same file or in a file
  included with it, which Kerberos 1.22 and later skip and earlier releases read, it
  gets that cache and the usual three below, the keyring among them. When neither names
  one the helper can read (krb5.conf sets none, or uses `%{username}`), it gets each of
  the usual three that exist: `/tmp/krb5cc_UID`, KCM's socket (above), and the keyring,
  whether or not the ticket is in it.
- **Reading the system:** world-readable files under `/usr` and the configuration files
  above, `/etc/passwd` among them.
- **The rest of the kernel.** The seccomp filter is a deny list: a kernel bug in a system
  call a session makes (networking, files, memory) can still be reached.
- **Less on older kernels and other architectures.** Without landlock (Linux before
  5.13, or a kernel that doesn't enable it) files aren't restricted, and the self-test
  fails. Landlock's first version (Linux 5.13 to 5.18) refuses moving a file to another
  folder, even within a shared folder. Seccomp is applied on x86_64 and aarch64 only:
  elsewhere none of the system calls it refuses are refused, and before landlock ABI 9
  every UNIX socket with a path is reachable even when no device needs one.
- **A resolver file replaced during a session.** The sandbox allows the file
  `/etc/resolv.conf` is, not its name: when a program replaces it by renaming a new file
  over it, the session's later lookups fail (a redirection, a gateway). When it is a link
  into systemd-resolved's, NetworkManager's, resolvconf's or the Flatpak's folder, that
  folder is allowed and this doesn't happen.

In the Flatpak, the helper applies the same sandbox on top of Flatpak's. Flatpak's
seccomp filter refuses some calls itself (the kernel keyring, `ptrace`, new user
namespaces) but not seccomp or landlock, bubblewrap has already set `no_new_privs`, and
Flatpak's `/etc/resolv.conf` is a link into `/run/host/monitor`. Each Flatpak build checks
this: the manifest's tests run the helper's self-test (`scripts/sandbox-check.py`) in the
build's own Flatpak sandbox.

### The helper's sandbox on macOS

On macOS the helper applies a Seatbelt profile to itself at the same point, with
`sandbox_init` ([ADR 0011](decisions/0011-engine-helper-macos.md)): the mechanism under
App Sandbox, without App Sandbox's entitlements, so it works with Transom.app's ad hoc
signature. The profile refuses everything it doesn't allow, and is written for each
connection from what it shares. An exploited engine in the helper then:

- **Can't read your files.** It can read the system's libraries, frameworks and
  configuration (name resolution, Kerberos, time zones), the bundle's libraries, CA
  certificates and OpenSSL configuration, FreeRDP's machine-wide folders and its own
  folder, and write only FreeRDP's licence cache (and its printers' settings, when the
  connection shares printers) and the folders the connection shares, as on Linux. Not
  your home
  folder or the temporary folders, and it can't run a program. It can see any file's
  metadata (that a path exists, its size and owner), as on Linux, but not list a
  folder or read a file.
- **Can't reach your other programs' services.** It may look up only the services name
  resolution and the C library need (mDNSResponder, the DNS configuration, user and
  group names, notifications), and for a connection with sound, Core Audio's. Not the
  keychain, the pasteboard, the window server, Launch Services, preferences or privacy
  permissions. The only UNIX sockets it can connect to are mDNSResponder's and those
  of the connection's devices (CUPS, for printers).
- **Can't touch your other processes.** Signalling them and reading their arguments
  and environment are refused. It can't accept connections, and it has none of the
  descriptors it inherited except its connection to Transom.

What it still has: the network and everything of its session, as on Linux; reading the
system's world-readable configuration; and, for a connection with sound, Core Audio.
Connections that record from the microphone or share smart cards don't run in the
helper on macOS: the microphone's privacy permission and CryptoTokenKit are services
the sandbox refuses. `sandbox_init` is deprecated, and Apple documents neither it nor
the profile language for other developers: if a macOS release stops accepting the
profile, the helper can't start a session and says so, and the connection fails rather
than running unconfined. The same self-test runs on macOS (`cargo test` and
`scripts/check-macos-bundle.sh` in CI).

### The helper's sandbox on Windows

On Windows Transom starts the helper in an AppContainer
([ADR 0010](decisions/0010-engine-helper-windows.md)): Windows' sandbox for apps, which
needs no signing. Its process runs as you, but every access check also needs a grant to
its container, and nothing of yours grants one. Each running helper has a container of
its own, so two connections' helpers can't reach each other. An exploited engine in the
helper then:

- **Can't read or change your files.** It can read Windows' own folders and the
  install folder (Program Files, or a folder the installer opened to AppContainers),
  and read and write only its container's folder, which holds its FreeRDP folder and
  its temporary files. Not your profile, your documents or other programs' data.
- **Can't touch your other processes or programs.** It can't open Transom's process or
  any other, start a program (directly or through a service, WMI or COM), or open the
  session's named objects. It is in a job that holds no other process and that Windows
  ends when Transom exits, however Transom exits.
- **Can't reach your desktop.** The job keeps it from other windows, the clipboard,
  the desktop and the system's settings, and the helper has no window.
- **Inherits nothing but its connection.** It gets the two pipes to Transom, and the
  null device and Transom's log as its standard handles, and no other handle of
  Transom's. Its environment is a short list, without `PATH`.
- **Can't load what it wrote.** It loads no DLL from a network share and none that
  its container could write, no font but the system's, and none of Windows' legacy
  extension DLLs; these are set when it starts, so it can't turn them off.

What it still has: the network (the internet, and home, work and domain networks: not
this computer's loopback address); everything of its session, as on Linux; reading
Windows' own folders and settings that every app may read; and, for a connection with
sound, playing it. Before each connection Transom removes what a previous helper could
have left in the container's FreeRDP folder for the next one to trust without asking (a
stored server certificate, CA certificates), and its temporary files; FreeRDP's licence
store stays.

An AppContainer can read only folders that let ALL APPLICATION PACKAGES read them. Program
Files does, and the installer lets them read Transom's folders in the install folder
elsewhere (and, installing for all users, FreeRDP's machine-wide configuration folders).
The zip keeps no permissions, and its files aren't in a folder of their own: unpack it
into a new folder (Extract All does), since every AppContainer can read what is in the
folder once the helper can. Unpacked outside Program Files, the folder needs
`icacls "<folder>" /grant "*S-1-15-2-1:(OI)(CI)RX" /T` (the quotes keep
PowerShell from reading the parentheses) before the helper can start, or each
connection fails with an error that says so. `transom-engine --sandbox-check` starts
the helper as Transom does and tries what it must refuse; the Windows build runs it on
the bundle.

## Bundled libraries

| Package | FreeRDP, FFmpeg, OpenSSL, … come from | Security fixes arrive |
|---|---|---|
| .deb, .rpm, Arch | The distribution; FreeRDP 3.33.1 or later is required, as older releases have known security problems a server can exploit (Debian 13: from trixie-backports) | With the distribution's updates (Debian 13: FreeRDP's through trixie-backports) |
| Flatpak | FreeRDP and pcsc-lite built from pinned sources; FFmpeg from the runtime's codecs-extra extension, the rest from the GNOME runtime | The runtime with Flathub's updates; FreeRDP and pcsc-lite with a Transom release |
| AppImage | FreeRDP built from the Flatpak's pinned source, with its patches and options; the rest bundled from Debian 13 | With a Transom release |
| macOS, Windows | Bundled from Homebrew and MSYS2 | With a Transom release |
| Android | FreeRDP built from the Flatpak's pinned source, with Android's options; OpenSSL, GTK and the rest built from pinned sources; H.264 decoded by Android, outside Transom's process | With a Transom release; the H.264 decoder with Android's updates |

Transom rebuilds and releases when one of these libraries publishes a security fix
([SECURITY.md](../SECURITY.md)); a daily workflow
([bundled-libraries.yml](../.github/workflows/bundled-libraries.yml), with
`scripts/bundled-versions.py`) opens an issue when their versions move. Every library
FreeRDP, WinPR and FFmpeg link is either watched or listed as deliberately not watched
(encoders, which only encode), and building a package fails otherwise
(`bundled-versions.py --closure`); for Android, whose libraries are all built from the
pins in `build-aux/android/`, the check reads the pins themselves.

On Android, FreeRDP checks server certificates against Android's own CA certificates,
the ones it ships (`system:` in its key store), and not CAs that a user or a device
administrator installed: a server whose certificate one of those signed is trusted on
first use instead. OpenSSL's legacy provider is built into its library, as OpenSSL would
look for it in a folder an app doesn't have. Android grants the package the network, a foreground
service with its notification (sessions with the window hidden), and, when you allow
them, notifications and the microphone; with the window hidden, Android cuts the
microphone off. Android's device-to-device transfer copies Transom's connections and
trusted certificates to a new device, but not usable passwords: their key stays in the
old device's Keystore. GTK reads its settings and CSS from the app's folder in shared
storage (`Android/data/io.github.jm2.transom`), which no other app can write, but a
computer connected over USB to the unlocked device can.

The macOS and Windows packages bring Mozilla's CA certificates and OpenSSL's legacy
provider (MD4 and RC4, for NTLM and RDP licensing). Homebrew's libraries name files in
Homebrew's prefix (OpenSSL's configuration, which can load any library; its CA
certificates and modules; GIO's modules), so the macOS launcher points them into the
app, and CI checks the app with Homebrew moved aside (`scripts/check-macos-bundle.sh`).
The bundled CA certificates are a default: an `SSL_CERT_FILE` in your environment
replaces them, and an `SSL_CERT_DIR` adds its certificates to them (a directory
prepared with `openssl rehash`, which OpenSSL needs to find them; on Windows,
`OPENSSL_CONF` and `OPENSSL_MODULES` are honoured too).
Two compiled-in paths remain that no setting redirects. FreeRDP and WinPR read
system-wide settings from a configuration directory, without checking who owns the
files: one there can change any FreeRDP default, accept every server certificate
(`certificates.json`) or weaken NTLM (`ntlm.json`). On macOS the directory is inside
Homebrew's FreeRDP keg (`/opt/homebrew/Cellar/freerdp/<version>/etc`, and WinPR's
keyboard map beside it), which only an
account that can write to Homebrew's prefix can create. On Windows it is
`C:\ProgramData\FreeRDP`, and WinPR also reads a keyboard map from
`\clang64\share\WinPR` on the current drive; Windows lets every account create
folders in `C:\ProgramData` and `C:\`, so on a computer other people log in to, an
administrator should create `C:\ProgramData\FreeRDP` and `C:\clang64` and let only
administrators write to them. Making the packages do this, or building FreeRDP without
these paths, is still to do.

The Windows installer puts an install for all users in Program Files by default, which only
administrators can change. Installing for all users anywhere else, it makes the install
folder belong to Administrators and lets only them and SYSTEM change it, before any
file goes in: a folder an administrator makes elsewhere, such as `C:\Transom`, lets every
account change what is in it, and Transom loads the DLLs and modules installed there.
Files already in the folder with permissions of their own keep them. Setup stops if the
folder can't be locked (on a drive without permissions, such as FAT), or if it or a
folder above it is a link: the permissions would go to wherever the link leads. It holds
the folder open while it changes them, and checks that it opened the folder it asked
for, so a link swapped in above it meanwhile is found, not followed. An account that
can rename a folder above the install folder could still put its own files at that path
later, so for all users, install in Program Files or in a folder only administrators can
change. An install for the current user only is left as it is.

## The engine's `unsafe` code

Transom's Rust code denies `unsafe` everywhere except where it calls C: the FreeRDP
engine (`crates/transom-view-freerdp`), the C API, and the macOS and Android glue; the
helper's sandbox, for the system calls it makes directly; and the Win32 calls
(`crates/transom-view-win32`). The FreeRDP crate
has about 200 `unsafe` blocks and functions, written with AI assistance; a line-by-line
human review is still to come. [unsafe-review.md](unsafe-review.md) is its guide: every
site, ordered by how directly a server's data reaches it.
