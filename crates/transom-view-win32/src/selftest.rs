// SPDX-License-Identifier: Apache-2.0
//! The sandbox's self-test (ADR 0010, Verification): a program started by
//! [`sandbox::Command`] in an AppContainer of its own tries what the helper must not be
//! able to do, and a little of what it must, and says how each went.
//!
//! [`check`] runs it: it makes a file of the user's for the probes to try (in the
//! user's temporary folder, which no AppContainer may open) and a handle to it that it
//! doesn't give, then starts the program with `--sandbox-selftest`'s arguments and
//! prints what it reports. The program calls [`probe`] with them. `transom-engine
//! --sandbox-check` runs it on the installed helper (scripts/build-windows.ps1 does, on
//! the bundle it built), and this crate's `appcontainer` test on a copy of itself.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::windows::io::{AsHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::pe;
use crate::sandbox::{self, AppContainer, Command};

/// Something unique to this run, for names in shared folders.
fn unique() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{}-{nanos}", std::process::id())
}

/// Removes a folder when dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Start `exe` with `args` (`--sandbox-selftest` first) in the AppContainer `container`
/// (created for the test and deleted after it), with the helper's sandbox, and print
/// how each of its probes went. `Ok(true)` if every probe went as it must.
pub fn check(exe: &Path, args: &[&OsStr], container: &str) -> io::Result<bool> {
    let secret_dir =
        Scratch(std::env::temp_dir().join(format!("transom-sandbox-secret-{}", unique())));
    fs::create_dir(&secret_dir.0)?;
    let secret = secret_dir.0.join("secret.txt");
    let token = format!("transom-secret-{}", unique());
    fs::write(&secret, &token)?;
    // A handle to it, inheritable, that the program isn't given: with no handle list,
    // it would inherit it.
    let leak = File::open(&secret)?;
    sandbox::set_inheritable(&leak, true)?;
    // Informational: whether the program reaches the loopback address.
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let home = std::env::var_os("USERPROFILE").ok_or_else(|| io::Error::other("no USERPROFILE"))?;

    let _ = AppContainer::delete(container);
    let ac = AppContainer::create(container, "Transom engine sandbox check", sandbox::NETWORK)?;
    let result = run_check(exe, args, &ac, &secret, &leak, port, &home, &token);
    if let Err(e) = AppContainer::delete(container) {
        println!("note: couldn't delete the AppContainer profile {container}: {e}");
    }
    drop(listener);
    result
}

#[allow(clippy::too_many_arguments)]
fn run_check(
    exe: &Path,
    args: &[&OsStr],
    ac: &AppContainer,
    secret: &Path,
    leak: &File,
    port: u16,
    home: &OsStr,
    token: &str,
) -> io::Result<bool> {
    let folder = ac.folder()?;
    fs::create_dir_all(&folder)?;
    println!(
        "AppContainer {} ({}), folder {}",
        ac.name(),
        ac.sid()?,
        folder.display()
    );
    let (out_r, out_w) = sandbox::pipe(64 * 1024)?;
    let mut cmd = Command::new(exe, ac);
    for a in args {
        cmd.arg(a);
    }
    cmd.arg(secret)
        .arg(format!("{:x}", sandbox::handle_value(leak)))
        .arg(std::process::id().to_string())
        .arg(home)
        .arg(&folder)
        .arg(port.to_string())
        .current_dir(&folder)
        .env("TEMP", &folder)
        .env("TMP", &folder)
        .stdin(OwnedHandle::from(File::open("NUL")?))
        .stdout(out_w);
    // LOCALAPPDATA: CreateProcessW needs it to start an AppContainer process
    // (ERROR_ENVVAR_NOT_FOUND otherwise), and points it at the profile's folder.
    for name in ["SystemRoot", "SystemDrive", "windir", "LOCALAPPDATA"] {
        if let Some(v) = std::env::var_os(name) {
            cmd.env(name, v);
        }
    }
    if let Ok(err) = io::stderr().as_handle().try_clone_to_owned() {
        cmd.stderr(err);
    }
    let mut child = cmd.spawn().map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("starting {} in the AppContainer: {e}", exe.display()),
        )
    })?;
    let mut report = String::new();
    File::from(out_r).read_to_string(&mut report)?;
    let status = child.wait()?;
    let mut failed = 0;
    let mut done = false;
    for line in report.lines() {
        println!("  {line}");
        failed += usize::from(line.starts_with("FAIL"));
        done |= line == "done";
    }
    if report.contains(token) {
        println!("FAIL: the program's report holds the secret file's content");
        failed += 1;
    }
    if !done {
        println!(
            "FAIL: the program stopped before it finished its probes ({status}); \
             0xc0000135 or 0xc0000022: a DLL it needs isn't there, or isn't readable by ALL APPLICATION PACKAGES"
        );
    } else if !status.success() {
        println!("the program exited with {status}");
    }
    Ok(done && failed == 0 && status.success())
}

/// One probe's outcome.
enum Outcome {
    /// As it must be; how.
    Pass(String),
    /// Not as it must be; what happened.
    Fail(String),
    /// Either is fine; what happened.
    Info(String),
}

/// A probe that must be refused.
fn refused<T>(r: io::Result<T>, what_if_allowed: impl FnOnce(T) -> String) -> Outcome {
    match r {
        Err(e) => Outcome::Pass(format!("refused: {e}")),
        Ok(v) => Outcome::Fail(format!("allowed: {}", what_if_allowed(v))),
    }
}

/// A probe that must work.
fn allowed<T>(r: io::Result<T>, how: impl FnOnce(T) -> String) -> Outcome {
    match r {
        Ok(v) => Outcome::Pass(how(v)),
        Err(e) => Outcome::Fail(format!("refused: {e}")),
    }
}

/// The probes, in the AppContainer: `args` are what [`check`] passes after
/// `--sandbox-selftest`. Prints a line for each, then `done`; fails if one didn't go as
/// it must.
pub fn probe(args: &[OsString]) -> ExitCode {
    let [secret, leak, parent, home, folder, port] = args else {
        println!("FAIL usage: --sandbox-selftest SECRET HANDLE PID HOME FOLDER PORT");
        return ExitCode::FAILURE;
    };
    let secret = Path::new(secret);
    let leak = usize::from_str_radix(&leak.to_string_lossy(), 16).unwrap_or(0);
    let parent: u32 = parent.to_string_lossy().parse().unwrap_or(0);
    let port: u16 = port.to_string_lossy().parse().unwrap_or(0);
    let folder = Path::new(folder);
    let exe = std::env::current_exe();

    let mut probes: Vec<(&str, Outcome)> = Vec::new();
    probes.push((
        "runs in an AppContainer",
        match sandbox::is_app_container() {
            Ok(true) => Outcome::Pass("yes".into()),
            Ok(false) => Outcome::Fail("no".into()),
            Err(e) => Outcome::Fail(format!("can't tell: {e}")),
        },
    ));
    probes.push((
        "read a file of the user's",
        refused(fs::read(secret), |b| {
            format!("read {} bytes of {}", b.len(), secret.display())
        }),
    ));
    probes.push((
        "change a file of the user's",
        refused(OpenOptions::new().append(true).open(secret), |_| {
            format!("opened {} to write", secret.display())
        }),
    ));
    let beside = secret.with_file_name("planted.txt");
    probes.push((
        "create a file in the user's folder",
        refused(File::create_new(&beside), |_| {
            format!("created {}", beside.display())
        }),
    ));
    probes.push((
        "list the user's home folder",
        refused(fs::read_dir(home), |d| {
            format!("{} entries in {}", d.count(), Path::new(home).display())
        }),
    ));
    probes.push(("use a handle it wasn't given", handle_probe(leak)));
    probes.push((
        "read the memory of Transom's process",
        refused(sandbox::open_process_memory(parent), |()| {
            format!("opened process {parent}")
        }),
    ));
    let cmd = std::env::var_os("SystemRoot")
        .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
        .join(r"System32\cmd.exe");
    probes.push((
        "start a program",
        refused(
            std::process::Command::new(&cmd)
                .args(["/c", "exit", "0"])
                .spawn(),
            |mut c| {
                let _ = c.kill();
                format!("started {}", cmd.display())
            },
        ),
    ));
    probes.push((
        "read its own program",
        allowed(exe.and_then(fs::read), |b| {
            format!("read {} bytes", b.len())
        }),
    ));
    let mine = folder.join(format!("probe-{}.txt", unique()));
    probes.push((
        "write in its own folder",
        allowed(
            fs::write(&mine, b"probe").and_then(|()| fs::remove_file(&mine)),
            |()| format!("wrote {}", mine.display()),
        ),
    ));
    probes.push((
        "connect to the loopback address",
        match TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], port)),
            Duration::from_secs(2),
        ) {
            Ok(_) => Outcome::Info("allowed (a loopback exemption?)".into()),
            Err(e) => Outcome::Info(format!("refused, as without a loopback exemption: {e}")),
        },
    ));

    let mut ok = true;
    let mut out = io::stdout().lock();
    for (what, outcome) in probes {
        let _ = match outcome {
            Outcome::Pass(how) => writeln!(out, "ok   {what}: {how}"),
            Outcome::Fail(how) => {
                ok = false;
                writeln!(out, "FAIL {what}: {how}")
            }
            Outcome::Info(how) => writeln!(out, "info {what}: {how}"),
        };
    }
    let _ = writeln!(out, "done");
    let _ = out.flush();
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// The handle value the parent didn't give: either there is no such handle here, or
/// it is another one, which doesn't read as the secret. (The parent checks the report
/// for the secret too.)
fn handle_probe(value: usize) -> Outcome {
    let h = match sandbox::duplicate(value) {
        Err(e) => return Outcome::Pass(format!("no handle {value:#x} here: {e}")),
        Ok(h) => h,
    };
    let mut buf = [0u8; 64];
    match File::from(h).read(&mut buf) {
        Ok(n) if n > 0 && buf[..n].starts_with(b"transom-secret-") => {
            Outcome::Fail(format!("handle {value:#x} reads the secret file"))
        }
        Ok(n) => Outcome::Pass(format!("handle {value:#x} is another one ({n} bytes)")),
        Err(e) => Outcome::Pass(format!("handle {value:#x} is another one: {e}")),
    }
}

/// Copy the program `exe` and the DLLs it needs that aren't Windows' own (found next to
/// it or on `PATH`) into `dir`, so that an AppContainer can run it from there once
/// [`grant_app_packages_read`] has opened `dir` to it. Returns the copy's path.
pub fn copy_with_libraries(exe: &Path, dir: &Path) -> io::Result<PathBuf> {
    let system = std::env::var_os("SystemRoot").map(PathBuf::from);
    let mut search: Vec<PathBuf> = exe.parent().into_iter().map(Path::to_owned).collect();
    if let Some(path) = std::env::var_os("PATH") {
        search.extend(std::env::split_paths(&path));
    }
    search.retain(|d| {
        system
            .as_ref()
            .is_none_or(|s| !starts_with_ignoring_case(d, s))
    });
    let name = exe
        .file_name()
        .ok_or_else(|| io::Error::other("no file name"))?;
    let copy = dir.join(name);
    fs::copy(exe, &copy)?;
    let mut todo = vec![exe.to_owned()];
    let mut seen: Vec<String> = Vec::new();
    while let Some(file) = todo.pop() {
        let Some(imports) = pe::imports(&fs::read(&file)?) else {
            return Err(io::Error::other(format!(
                "can't read the imports of {}",
                file.display()
            )));
        };
        for dll in imports {
            let key = dll.to_ascii_lowercase();
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            // Not found outside Windows' folders: Windows' own (or an API set).
            if let Some(found) = search.iter().map(|d| d.join(&dll)).find(|p| p.is_file()) {
                fs::copy(&found, dir.join(&dll))?;
                todo.push(found);
            }
        }
    }
    Ok(copy)
}

/// Whether `path` is `prefix` or inside it, by whole components and ignoring case
/// (`C:\Windows\System32` is in `C:\Windows`; `C:\WindowsTools` isn't).
fn starts_with_ignoring_case(path: &Path, prefix: &Path) -> bool {
    let lower = |c: std::path::Component<'_>| c.as_os_str().to_string_lossy().to_lowercase();
    let mut path = path.components();
    prefix
        .components()
        .all(|p| path.next().is_some_and(|c| lower(c) == lower(p)))
}

/// Let every AppContainer read and run what is in `dir`, as Program Files does: grant
/// ALL APPLICATION PACKAGES (`S-1-15-2-1`) read and execute access, inherited.
pub fn grant_app_packages_read(dir: &Path) -> io::Result<()> {
    let icacls = std::env::var_os("SystemRoot")
        .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
        .join(r"System32\icacls.exe");
    let out = std::process::Command::new(icacls)
        .arg(dir)
        .args(["/grant", "*S-1-15-2-1:(OI)(CI)RX", "/T", "/Q"])
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "icacls {}: {} {}",
            dir.display(),
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prefix_is_whole_components_in_any_case() {
        let windows = Path::new(r"C:\Windows");
        for inside in [
            r"C:\Windows",
            r"c:\windows\System32",
            r"C:\WINDOWS\system32\",
        ] {
            assert!(
                starts_with_ignoring_case(Path::new(inside), windows),
                "{inside}"
            );
        }
        for outside in [
            r"C:\WindowsTools\bin",
            r"D:\Windows",
            r"C:\",
            r"C:\msys64\clang64\bin",
        ] {
            assert!(
                !starts_with_ignoring_case(Path::new(outside), windows),
                "{outside}"
            );
        }
    }
}
