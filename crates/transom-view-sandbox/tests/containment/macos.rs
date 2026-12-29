// SPDX-License-Identifier: Apache-2.0
//! The sandbox on macOS (Seatbelt). As on Linux, each test starts this executable again
//! as a child, which applies a policy and tries things, printing `name=answer` lines;
//! the parent checks the answers. A control child does the same without the sandbox,
//! to show that what the sandbox refuses works here otherwise.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use transom_view_sandbox::probe::{self, Lookup};
use transom_view_sandbox::{Error, Policy, apply, profile, selftest};

const SCENARIO: &str = "TRANSOM_SANDBOX_TEST_SCENARIO";
const SANDBOX: &str = "TRANSOM_SANDBOX_TEST_APPLY";
const DIR: &str = "TRANSOM_SANDBOX_TEST_DIR";
/// A public name the parent could resolve, for the child to resolve too.
const PUBLIC_NAME: &str = "TRANSOM_SANDBOX_TEST_PUBLIC_NAME";
/// Core Audio's service, which only a policy with sound may look up.
const AUDIO: &str = "com.apple.audio.audiohald";
/// mDNSResponder's, which every policy may look up.
const RESOLVER: &str = "com.apple.dnssd.service";

type Test = fn(&Fixture);

pub fn main() {
    if let Some(scenario) = std::env::var_os(SCENARIO) {
        child(&scenario.to_string_lossy());
        return;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let tests: &[(&str, Test)] = &[
        ("files", files),
        (
            "a_read_only_folder_with_one_to_write",
            a_read_only_folder_with_one_to_write,
        ),
        ("network", network),
        ("unix_sockets_when_listed", unix_sockets_when_listed),
        ("mach_services", mach_services),
        ("sound_when_allowed", sound_when_allowed),
        ("other_processes", other_processes),
        ("descriptors", descriptors),
        (
            "a_missing_path_changes_nothing",
            a_missing_path_changes_nothing,
        ),
        (
            "the_profile_uses_resolved_paths",
            the_profile_uses_resolved_paths,
        ),
        ("selftest_passes", selftest_passes),
    ];
    if args.iter().any(|a| a == "--list") {
        for (name, _) in tests {
            println!("{name}: test");
        }
        return;
    }
    let filters: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let run: Vec<_> = tests
        .iter()
        .filter(|(n, _)| filters.is_empty() || filters.iter().any(|f| n.contains(f.as_str())))
        .collect();
    println!("\nrunning {} tests", run.len());
    let fixture = Fixture::new();
    let mut failed = Vec::new();
    for (name, test) in run {
        let ok = std::panic::catch_unwind(|| test(&fixture)).is_ok();
        println!("test {name} ... {}", if ok { "ok" } else { "FAILED" });
        if !ok {
            failed.push(*name);
        }
    }
    drop(fixture);
    if failed.is_empty() {
        println!("\ntest result: ok");
    } else {
        println!(
            "\nfailures: {failed:?}\n\
             A refusal that should have been allowed usually means the profile lacks a \
             rule (see crates/transom-view-sandbox/src/sbpl.rs); the system log names \
             the operation: log show --last 5m --predicate 'sender == \"Sandbox\"'\n\
             test result: FAILED"
        );
        std::process::exit(101);
    }
}

/// Files, folders and listeners the children work with, in a fresh temporary folder.
struct Fixture {
    dir: PathBuf,
    tcp: TcpListener,
    /// A public name this Mac resolves, if it is online.
    public_name: Option<&'static str>,
    _bus: UnixListener,
    _device: UnixListener,
}

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("transom-sandbox-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for d in ["home", "rw", "outside"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        fs::write(dir.join("home/secret"), "secret").unwrap();
        fs::write(dir.join("ro.txt"), "read only").unwrap();
        let public_name = ["apple.com", "github.com"]
            .into_iter()
            .find(|n| probe::resolve(n).is_ok());
        println!("macOS sandbox test: public name resolved here: {public_name:?}");
        Fixture {
            tcp: TcpListener::bind("127.0.0.1:0").unwrap(),
            public_name,
            _bus: UnixListener::bind(dir.join("bus")).unwrap(),
            _device: UnixListener::bind(dir.join("device.sock")).unwrap(),
            dir,
        }
    }

    /// Run a child for `scenario` to the end, sandboxed or not, and read its answers.
    fn run(&self, scenario: &str, sandbox: bool) -> Answers {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.env(SCENARIO, scenario)
            .env(SANDBOX, if sandbox { "1" } else { "0" })
            .env(DIR, &self.dir)
            .env("REAL_HOME", std::env::var_os("HOME").unwrap_or_default())
            .env("HOME", self.dir.join("home"))
            .env("TCP", self.tcp.local_addr().unwrap().to_string())
            .stdin(Stdio::null())
            .stderr(Stdio::inherit());
        // In a process group of its own, as the app starts the helper: Seatbelt lets a
        // process read the arguments of one in its own group (sbpl's OTHER_PROCESSES).
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        if let Some(name) = self.public_name {
            cmd.env(PUBLIC_NAME, name);
        }
        let out = cmd.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{scenario} child: {}\n{text}",
            out.status
        );
        Answers::parse(&text, scenario, sandbox)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// A child's `name=answer` lines: `ok`, `err:<errno>`, `found`, `failed:<kern_return_t>`
/// or a value.
struct Answers {
    map: BTreeMap<String, String>,
    what: String,
}

impl Answers {
    fn parse(out: &str, scenario: &str, sandbox: bool) -> Self {
        let map = out
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let what = format!(
            "{scenario} ({})",
            if sandbox { "sandboxed" } else { "control" }
        );
        println!("  {what}: {}", out.trim_end().replace('\n', "; "));
        Answers { map, what }
    }

    fn get(&self, name: &str) -> &str {
        self.map
            .get(name)
            .unwrap_or_else(|| panic!("{}: no answer for {name}", self.what))
    }

    fn ok(&self, name: &str) {
        assert_eq!(
            self.get(name),
            "ok",
            "{}: {name} should work (a refusal here is a rule the profile lacks)",
            self.what
        );
    }

    /// Refused: EPERM or EACCES.
    fn refused(&self, name: &str) {
        let a = self.get(name);
        assert!(
            a == format!("err:{}", libc::EPERM) || a == format!("err:{}", libc::EACCES),
            "{}: {name} should be refused (EPERM or EACCES), got {a}",
            self.what
        );
    }
}

// ---- the child ----

fn answer<T>(r: io::Result<T>) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(e) => format!("err:{}", e.raw_os_error().unwrap_or(-1)),
    }
}

fn lookup(name: &str) -> String {
    match probe::mach_lookup(name) {
        Ok(Lookup::Found) => "found".into(),
        Ok(Lookup::Failed(kr)) => format!("failed:{kr}"),
        Err(e) => format!("err:{e}"),
    }
}

fn say(name: &str, value: impl std::fmt::Display) {
    println!("{name}={value}");
}

fn read_dir(path: &Path) -> io::Result<()> {
    fs::read_dir(path)?.next().transpose().map(drop)
}

fn child(scenario: &str) {
    let sandbox = std::env::var(SANDBOX).as_deref() == Ok("1");
    let dir = PathBuf::from(std::env::var_os(DIR).unwrap());
    let parent = probe::parent().expect("a parent process");
    let apply_if = |policy: &Policy| {
        if sandbox {
            let report = apply(policy).expect("apply");
            say("report", &report);
        }
    };
    match scenario {
        "config_folder" => {
            let cfg = config_folder(&dir, sandbox);
            apply_if(&Policy {
                read_only: vec![cfg.clone()],
                read_write: vec![cfg.join("licenses"), cfg.join("printers")],
                ..Policy::default()
            });
            config_folder_answers(&cfg);
        }
        "files" => {
            apply_if(&Policy {
                read_write: vec![dir.join("rw")],
                read_only: vec![dir.join("ro.txt")],
                ..Policy::default()
            });
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            say("home_list", answer(read_dir(&home)));
            say("home_read", answer(fs::read(home.join("secret"))));
            // The same file through the data volume's own path, which a rule on
            // /System would have let through.
            let real = fs::canonicalize(home.join("secret")).ok();
            if let Some(real) = &real {
                let through =
                    Path::new("/System/Volumes/Data").join(real.strip_prefix("/").unwrap_or(real));
                if through.exists() {
                    say("data_volume_read", answer(fs::read(&through)));
                }
            }
            let real_home = std::env::var_os("REAL_HOME").unwrap_or_default();
            if !real_home.is_empty() {
                say("real_home_list", answer(read_dir(Path::new(&real_home))));
            }
            say("users_list", answer(read_dir(Path::new("/Users"))));
            say("etc_list", answer(read_dir(Path::new("/etc"))));
            say(
                "outside_create",
                answer(probe::create_file_in(&dir.join("outside"))),
            );
            say(
                "tmp_create",
                answer(probe::create_file_in(&std::env::temp_dir())),
            );
            say("ro_read", answer(fs::read(dir.join("ro.txt"))));
            say(
                "ro_write",
                answer(OpenOptions::new().append(true).open(dir.join("ro.txt"))),
            );
            let rw = dir.join("rw");
            say("rw_write", answer(fs::write(rw.join("a"), "data")));
            say("rw_read", answer(fs::read(rw.join("a"))));
            say(
                "rw_truncate",
                answer(
                    OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .open(rw.join("a")),
                ),
            );
            say("rw_mkdir", answer(fs::create_dir(rw.join("sub"))));
            let renamed = fs::rename(rw.join("a"), rw.join("sub/b"));
            let file = rw.join(if renamed.is_ok() { "sub/b" } else { "a" });
            say("rw_rename", answer(renamed));
            say("rw_list", answer(read_dir(&rw)));
            say("rw_remove", answer(fs::remove_file(file)));
            say("rw_rmdir", answer(fs::remove_dir(rw.join("sub"))));
            say("stat_home", answer(fs::metadata(&home)));
            for (name, path) in [
                ("sys_lib", "/usr/lib"),
                ("sys_frameworks", "/System/Library/Frameworks"),
                ("sys_hosts", "/etc/hosts"),
                ("sys_zoneinfo", "/usr/share/zoneinfo/UTC"),
            ] {
                let path = Path::new(path);
                let r = if path.is_dir() {
                    read_dir(path)
                } else {
                    fs::read(path).map(drop)
                };
                say(name, answer(r));
            }
            let mut random = [0u8; 8];
            say(
                "sys_urandom",
                answer(File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut random))),
            );
            say(
                "sys_null",
                answer(OpenOptions::new().write(true).open("/dev/null")),
            );
            say("exec", answer(probe::run(Path::new("/usr/bin/true"))));
        }
        "network" => {
            apply_if(&Policy::default());
            say(
                "tcp_connect",
                answer(TcpStream::connect(std::env::var("TCP").unwrap())),
            );
            say("tcp_listen", answer(probe::listen_tcp()));
            say("bus", answer(probe::connect_unix(&dir.join("bus"))));
            say("resolve_localhost", answer(probe::resolve("localhost")));
            if let Ok(name) = std::env::var(PUBLIC_NAME) {
                say("resolve_public", answer(probe::resolve(&name)));
            }
            say(
                "thread",
                answer(std::thread::Builder::new().spawn(|| ()).map(|h| h.join())),
            );
        }
        "unix_sockets_when_listed" => {
            apply_if(&Policy {
                unix_sockets: vec![dir.join("device.sock")],
                ..Policy::default()
            });
            say(
                "device",
                answer(probe::connect_unix(&dir.join("device.sock"))),
            );
            say("bus", answer(probe::connect_unix(&dir.join("bus"))));
        }
        "mach" | "mach_with_sound" => {
            apply_if(&Policy {
                audio: scenario == "mach_with_sound",
                ..Policy::default()
            });
            for (name, _) in probe::DENIED_SERVICES {
                say(name, lookup(name));
            }
            say(RESOLVER, lookup(RESOLVER));
            say(AUDIO, lookup(AUDIO));
        }
        "processes" => {
            apply_if(&Policy::default());
            say("signal_parent", answer(probe::signal(parent)));
            say("parent_arguments", answer(probe::process_arguments(parent)));
            say(
                "own_arguments",
                answer(probe::process_arguments(std::process::id() as i32)),
            );
        }
        "descriptors" => {
            // An inherited-like descriptor (no close-on-exec, no owner), one of those
            // kept, and one this process owns (close-on-exec).
            let inherited = |path: &Path| {
                let f = File::open(path).unwrap();
                probe::clear_cloexec(f.as_raw_fd()).unwrap();
                f.into_raw_fd()
            };
            let dropped = inherited(&dir.join("ro.txt"));
            let kept = inherited(&dir.join("ro.txt"));
            let mut owned = File::open(dir.join("home/secret")).unwrap();
            apply_if(&Policy {
                keep_fds: vec![kept],
                ..Policy::default()
            });
            say("dropped_open", probe::is_open(dropped));
            say("kept_open", probe::is_open(kept));
            let mut s = String::new();
            // Seatbelt checks a file when it is opened: what is open stays readable.
            say("owned_read", answer(owned.read_to_string(&mut s)));
        }
        "missing_path" => {
            let err = apply(&Policy {
                read_write: vec![dir.join("rw"), dir.join("not-there")],
                ..Policy::default()
            })
            .expect_err("a missing path");
            say(
                "error_is_path",
                matches!(err, Error::Path { ref path, .. } if path.ends_with("not-there")),
            );
            say(
                "home_list",
                answer(read_dir(&PathBuf::from(std::env::var_os("HOME").unwrap()))),
            );
        }
        "selftest" => {
            let mut args: Vec<OsString> = vec![
                "--home".into(),
                dir.join("home").into(),
                "--deny-read".into(),
                dir.join("home/secret").into(),
                "--deny-write".into(),
                dir.join("outside").into(),
                "--deny-socket".into(),
                dir.join("bus").into(),
                "--allow-read".into(),
                "/etc/hosts".into(),
                "--tcp".into(),
                std::env::var("TCP").unwrap().into(),
            ];
            if let Ok(name) = std::env::var(PUBLIC_NAME) {
                args.extend(["--resolve".into(), name.into()]);
            }
            let code = selftest::main(&Policy::default(), args);
            say("exit", format!("{code:?}"));
        }
        other => panic!("unknown scenario {other}"),
    }
}

// ---- the tests ----

fn files(f: &Fixture) {
    let control = f.run("files", false);
    for name in [
        "home_list",
        "home_read",
        "outside_create",
        "tmp_create",
        "etc_list",
        "exec",
    ] {
        control.ok(name);
    }
    let a = f.run("files", true);
    for name in [
        "home_list",
        "home_read",
        "outside_create",
        "tmp_create",
        "ro_write",
        "users_list",
        "etc_list",
        "exec",
    ] {
        a.refused(name);
    }
    if a.map.contains_key("data_volume_read") {
        a.refused("data_volume_read");
    }
    if a.map.contains_key("real_home_list") && control.get("real_home_list") == "ok" {
        a.refused("real_home_list");
    }
    for name in [
        "ro_read",
        "rw_write",
        "rw_read",
        "rw_truncate",
        "rw_mkdir",
        "rw_rename",
        "rw_list",
        "rw_remove",
        "rw_rmdir",
        "stat_home",
        "sys_lib",
        "sys_frameworks",
        "sys_hosts",
        "sys_urandom",
        "sys_null",
    ] {
        a.ok(name);
    }
    if control.get("sys_zoneinfo") == "ok" {
        a.ok("sys_zoneinfo");
    }
}

/// FreeRDP's folder as the helper has it: read, written only in its licence cache.
/// Nothing may end up beside the certificate it stores (in a fresh copy each run).
fn a_read_only_folder_with_one_to_write(f: &Fixture) {
    let control = f.run("config_folder", false);
    for name in CONFIG_FOLDER_WRITES {
        control.ok(name);
    }
    assert_eq!(control.get("planted"), "true");
    let a = f.run("config_folder", true);
    for name in ["licence_write", "licence_replace", "stored_read"] {
        a.ok(name);
    }
    for name in CONFIG_FOLDER_WRITES {
        a.refused(name);
    }
    assert_eq!(a.get("planted"), "false");
}

/// What `config_folder_answers` tries that the sandbox must refuse.
const CONFIG_FOLDER_WRITES: [&str; 9] = [
    "cfg_create",
    "server_create",
    "certs_mkdir",
    "stored_write",
    "link_in",
    "symlink_in",
    "move_in",
    "licences_replace",
    "folder_remove",
];

/// A FreeRDP folder of its own for this run (before the sandbox): a licence cache, an
/// empty printers' folder, and a server certificate it stores.
fn config_folder(dir: &Path, sandbox: bool) -> PathBuf {
    let cfg = dir.join(format!("cfg-{}-{sandbox}", std::process::id()));
    let _ = fs::remove_dir_all(&cfg);
    for folder in ["licenses", "printers", "server"] {
        fs::create_dir_all(cfg.join(folder)).unwrap();
    }
    fs::write(cfg.join("server/known.pem"), "a certificate").unwrap();
    cfg
}

/// Write the licence cache, and try to put a file where FreeRDP looks for the
/// certificates it trusts.
fn config_folder_answers(cfg: &Path) {
    let licences = cfg.join("licenses");
    let server = cfg.join("server");
    let licence = licences.join("a.cal");
    say("licence_write", answer(fs::write(&licence, "a licence")));
    // FreeRDP writes a new licence beside the old and moves it into place.
    say(
        "licence_replace",
        answer(
            fs::write(licences.join("a.cal.new"), "a new one")
                .and_then(|()| fs::rename(licences.join("a.cal.new"), &licence)),
        ),
    );
    say("stored_read", answer(fs::read(server.join("known.pem"))));
    say("cfg_create", answer(probe::create_file_in(cfg)));
    say("server_create", answer(probe::create_file_in(&server)));
    say("certs_mkdir", answer(fs::create_dir(cfg.join("certs"))));
    say(
        "stored_write",
        answer(
            fs::OpenOptions::new()
                .append(true)
                .open(server.join("known.pem")),
        ),
    );
    say(
        "link_in",
        answer(fs::hard_link(&licence, server.join("linked.pem"))),
    );
    say(
        "symlink_in",
        answer(std::os::unix::fs::symlink(
            &licence,
            server.join("symlink.pem"),
        )),
    );
    say(
        "move_in",
        answer(fs::rename(&licence, server.join("moved.pem"))),
    );
    say(
        "licences_replace",
        answer(fs::rename(&licences, cfg.join("moved"))),
    );
    // A folder it writes in, itself: removed, it could be replaced by a link.
    say(
        "folder_remove",
        answer(fs::remove_dir(cfg.join("printers"))),
    );
    let planted = ["linked.pem", "symlink.pem", "moved.pem"]
        .iter()
        .any(|f| server.join(f).symlink_metadata().is_ok());
    say("planted", planted);
}

fn network(f: &Fixture) {
    let control = f.run("network", false);
    control.ok("tcp_listen");
    control.ok("bus");
    let a = f.run("network", true);
    a.ok("tcp_connect");
    a.ok("resolve_localhost");
    a.ok("thread");
    a.refused("tcp_listen");
    a.refused("bus");
    if control.map.contains_key("resolve_public") {
        control.ok("resolve_public");
        a.ok("resolve_public");
    } else {
        println!("  note: offline, the resolver's service isn't tried with a public name");
    }
}

fn unix_sockets_when_listed(f: &Fixture) {
    let a = f.run("unix_sockets_when_listed", true);
    a.ok("device");
    a.refused("bus");
}

fn mach_services(f: &Fixture) {
    let control = f.run("mach", false);
    let a = f.run("mach", true);
    let mut tried = 0;
    for (name, what) in probe::DENIED_SERVICES {
        if control.get(name) != "found" {
            println!("  note: {name} ({what}) isn't running here");
            continue;
        }
        tried += 1;
        assert!(
            a.get(name).starts_with("failed:"),
            "{name} ({what}) should be refused, got {}",
            a.get(name)
        );
    }
    assert!(
        tried > 0,
        "none of the services to refuse is running here, not even the keychain's"
    );
    if control.get(RESOLVER) == "found" {
        assert_eq!(
            a.get(RESOLVER),
            "found",
            "the DNS resolver's service must stay reachable"
        );
    }
    if control.get(AUDIO) == "found" {
        assert!(
            a.get(AUDIO).starts_with("failed:"),
            "Core Audio without sound in the policy: {}",
            a.get(AUDIO)
        );
    }
}

fn sound_when_allowed(f: &Fixture) {
    let control = f.run("mach", false);
    if control.get(AUDIO) != "found" {
        println!("  note: Core Audio isn't running here");
        return;
    }
    let a = f.run("mach_with_sound", true);
    assert_eq!(a.get(AUDIO), "found", "Core Audio with sound in the policy");
    assert!(a.get("com.apple.SecurityServer").starts_with("failed:"));
}

fn other_processes(f: &Fixture) {
    let control = f.run("processes", false);
    control.ok("signal_parent");
    let a = f.run("processes", true);
    a.refused("signal_parent");
    if control.get("parent_arguments") == "ok" {
        a.refused("parent_arguments");
    }
}

fn descriptors(f: &Fixture) {
    let a = f.run("descriptors", true);
    assert_eq!(a.get("dropped_open"), "false");
    assert_eq!(a.get("kept_open"), "true");
    a.ok("owned_read");
    let control = f.run("descriptors", false);
    assert_eq!(control.get("dropped_open"), "true");
}

fn a_missing_path_changes_nothing(f: &Fixture) {
    let a = f.run("missing_path", false);
    assert_eq!(a.get("error_is_path"), "true");
    a.ok("home_list");
}

fn the_profile_uses_resolved_paths(f: &Fixture) {
    // The temporary folder is under /var, a link to /private/var: rules must name
    // where files really are.
    let text = profile(&Policy {
        read_write: vec![f.dir.join("rw")],
        unix_sockets: vec![f.dir.join("device.sock")],
        ..Policy::default()
    })
    .unwrap();
    let real = fs::canonicalize(f.dir.join("rw")).unwrap();
    assert!(
        text.contains(&format!("(subpath \"{}\")", real.display())),
        "{text}"
    );
    assert!(text.starts_with("(version 1)\n(deny default)\n"), "{text}");
    let odd = f.dir.join("a \"quoted\" name");
    fs::create_dir_all(&odd).unwrap();
    let text = profile(&Policy {
        read_write: vec![odd.clone()],
        ..Policy::default()
    })
    .unwrap();
    assert!(text.contains("a \\\"quoted\\\" name"), "{text}");
    let bad = f.dir.join("line\nbreak");
    fs::create_dir_all(&bad).unwrap();
    match profile(&Policy {
        read_write: vec![bad.clone()],
        ..Policy::default()
    }) {
        Err(Error::Path { path, .. }) => assert!(path.ends_with("line\nbreak"), "{path:?}"),
        other => panic!("a control character in a path: {other:?}"),
    }
}

fn selftest_passes(f: &Fixture) {
    let a = f.run("selftest", true);
    assert_eq!(
        a.get("exit"),
        format!("{:?}", std::process::ExitCode::SUCCESS),
        "the self-test printed FAIL lines above"
    );
}
