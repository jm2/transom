// SPDX-License-Identifier: Apache-2.0
//! The sandbox on the running kernel. Each test starts this executable again as a
//! child, which applies a policy and tries things, printing `name=answer` lines; the
//! parent checks the answers. A control child does the same without the sandbox, to
//! show that what the sandbox refuses works here otherwise.
//!
//! Without landlock (an old kernel, or a container whose seccomp profile refuses it),
//! the filesystem checks are skipped with a message, unless
//! `TRANSOM_SANDBOX_REQUIRE_LANDLOCK=1`.
//!
//! On macOS the same is done for Seatbelt (`containment/macos.rs`).

fn main() {
    #[cfg(target_os = "linux")]
    linux::main();
    #[cfg(target_os = "macos")]
    macos::main();
}

#[cfg(target_os = "macos")]
#[path = "containment/macos.rs"]
mod macos;

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
    use std::os::fd::{AsFd, AsRawFd, IntoRawFd};
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
    use std::os::unix::process::ExitStatusExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};

    use transom_view_sandbox::{Policy, UnixSockets, apply, probe, selftest};

    const SCENARIO: &str = "TRANSOM_SANDBOX_TEST_SCENARIO";
    const SANDBOX: &str = "TRANSOM_SANDBOX_TEST_APPLY";
    const DIR: &str = "TRANSOM_SANDBOX_TEST_DIR";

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
            ("folders_listed_only", folders_listed_only),
            ("system_calls", system_calls),
            ("other_processes", other_processes),
            ("descriptors", descriptors),
            ("unix_sockets_when_listed", unix_sockets_when_listed),
            ("foreign_system_call_tables", foreign_system_call_tables),
            ("refuses_a_second_thread", refuses_a_second_thread),
            (
                "a_missing_path_changes_nothing",
                a_missing_path_changes_nothing,
            ),
            ("kernel_keyring_when_allowed", kernel_keyring_when_allowed),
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
            println!("\nfailures: {failed:?}\ntest result: FAILED");
            std::process::exit(101);
        }
    }

    /// Files, folders and listeners the children work with, in a fresh temporary folder.
    struct Fixture {
        dir: PathBuf,
        /// The kernel's landlock ABI, asked directly (not through `apply`).
        abi: Option<u32>,
        tcp: TcpListener,
        udp: UdpSocket,
        _bus: UnixListener,
        _device: UnixListener,
        _abstract: UnixListener,
    }

    impl Fixture {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("transom-sandbox-test-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            for d in ["home", "rw", "outside", "listed/sub"] {
                fs::create_dir_all(dir.join(d)).unwrap();
            }
            fs::write(dir.join("listed/sub/attribute"), "a device's").unwrap();
            fs::write(dir.join("home/secret"), "secret").unwrap();
            fs::write(dir.join("ro.txt"), "read only").unwrap();
            let abi = match transom_view_sandbox::landlock_abi() {
                Ok(abi) => Some(abi),
                Err(e) => {
                    if std::env::var_os("TRANSOM_SANDBOX_REQUIRE_LANDLOCK")
                        .is_some_and(|v| v == "1")
                    {
                        panic!("landlock is unavailable here: {e}");
                    }
                    println!("note: landlock is unavailable here ({e}): filesystem checks skipped");
                    None
                }
            };
            println!("kernel landlock ABI: {abi:?}");
            Fixture {
                tcp: TcpListener::bind("127.0.0.1:0").unwrap(),
                udp: UdpSocket::bind("127.0.0.1:0").unwrap(),
                _bus: UnixListener::bind(dir.join("bus")).unwrap(),
                _device: UnixListener::bind(dir.join("device.sock")).unwrap(),
                _abstract: UnixListener::bind_addr(
                    &SocketAddr::from_abstract_name(abstract_name(std::process::id())).unwrap(),
                )
                .unwrap(),
                dir,
                abi,
            }
        }

        fn landlock(&self) -> bool {
            self.abi.is_some_and(|a| a >= 1)
        }

        /// Start a child for `scenario`, sandboxed or not.
        fn spawn(&self, scenario: &str, sandbox: bool) -> Child {
            Command::new(std::env::current_exe().unwrap())
                .env(SCENARIO, scenario)
                .env(SANDBOX, if sandbox { "1" } else { "0" })
                .env(DIR, &self.dir)
                .env("REAL_HOME", std::env::var_os("HOME").unwrap_or_default())
                .env("HOME", self.dir.join("home"))
                .env("TCP", self.tcp.local_addr().unwrap().to_string())
                .env("UDP", self.udp.local_addr().unwrap().to_string())
                .env("PARENT_ID", std::process::id().to_string())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap()
        }

        /// Run a child to the end and read its answers.
        fn run(&self, scenario: &str, sandbox: bool) -> Answers {
            let mut child = self.spawn(scenario, sandbox);
            drop(child.stdin.take());
            let mut out = String::new();
            child
                .stdout
                .take()
                .unwrap()
                .read_to_string(&mut out)
                .unwrap();
            let status = child.wait().unwrap();
            assert!(status.success(), "{scenario} child: {status}\n{out}");
            Answers::parse(&out, scenario, sandbox)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn abstract_name(parent: u32) -> Vec<u8> {
        format!("transom-sandbox-test-{parent}").into_bytes()
    }

    /// A child's `name=answer` lines: `ok`, or `err:<errno>`, or a value.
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
            println!("  {what}: {out}", out = out.trim_end().replace('\n', "; "));
            Answers { map, what }
        }

        fn get(&self, name: &str) -> &str {
            self.map
                .get(name)
                .unwrap_or_else(|| panic!("{}: no answer for {name}", self.what))
        }

        fn ok(&self, name: &str) {
            assert_eq!(self.get(name), "ok", "{}: {name}", self.what);
        }

        fn errno(&self, name: &str, errno: i32) {
            assert_eq!(
                self.get(name),
                format!("err:{errno}"),
                "{}: {name}",
                self.what
            );
        }

        /// Refused: EPERM or EACCES.
        fn refused(&self, name: &str) {
            let a = self.get(name);
            assert!(
                a == format!("err:{}", libc::EPERM) || a == format!("err:{}", libc::EACCES),
                "{}: {name} should be refused, got {a}",
                self.what
            );
        }
    }

    // ---- the child ----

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
                OpenOptions::new()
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

    fn answer<T>(r: io::Result<T>) -> String {
        match r {
            Ok(_) => "ok".into(),
            Err(e) => format!("err:{}", e.raw_os_error().unwrap_or(-1)),
        }
    }

    fn say(name: &str, value: impl std::fmt::Display) {
        println!("{name}={value}");
    }

    /// What `apply` changes in the process, read without changing it: no_new_privs,
    /// dumpable, the capabilities and the number of seccomp filters.
    fn state() -> String {
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let fields: Vec<String> = status
            .lines()
            .filter(|l| {
                ["NoNewPrivs:", "CapEff:", "Seccomp_filters:"]
                    .iter()
                    .any(|f| l.starts_with(f))
            })
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        format!(
            "{} dumpable {:?}",
            fields.join(" "),
            rustix::process::dumpable_behavior().unwrap(),
        )
    }

    fn child(scenario: &str) {
        let sandbox = std::env::var(SANDBOX).as_deref() == Ok("1");
        let dir = PathBuf::from(std::env::var_os(DIR).unwrap());
        let parent: i32 = std::env::var("PARENT_ID").unwrap().parse().unwrap();
        let apply_if = |policy: &Policy| {
            if sandbox {
                let report = apply(policy).expect("apply");
                say("report", &report);
                say("unix_sockets", format!("{:?}", report.unix_sockets));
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
            "listing" => {
                apply_if(&Policy {
                    list_only: vec![dir.join("listed")],
                    ..Policy::default()
                });
                say("list", answer(fs::read_dir(dir.join("listed"))));
                say("list_sub", answer(fs::read_dir(dir.join("listed/sub"))));
                say("read", answer(fs::read(dir.join("listed/sub/attribute"))));
                say("outside_list", answer(fs::read_dir(dir.join("outside"))));
            }
            "files" => {
                apply_if(&Policy {
                    read_write: vec![dir.join("rw")],
                    read_only: vec![dir.join("ro.txt")],
                    ..Policy::default()
                });
                let home = PathBuf::from(std::env::var_os("HOME").unwrap());
                say("home_list", answer(fs::read_dir(&home)));
                say("home_read", answer(fs::read(home.join("secret"))));
                let real_home = std::env::var_os("REAL_HOME").unwrap_or_default();
                if !real_home.is_empty() {
                    say("real_home_list", answer(fs::read_dir(&real_home)));
                }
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
                // Landlock ABI 1 refuses a rename between folders: the file stays rw/a.
                let file = rw.join(if renamed.is_ok() { "sub/b" } else { "a" });
                say("rw_rename", answer(renamed));
                say("rw_list", answer(fs::read_dir(&rw)));
                say(
                    "rw_symlink",
                    answer(std::os::unix::fs::symlink("/etc/passwd", rw.join("link"))),
                );
                let _ = fs::remove_file(rw.join("link"));
                say("rw_remove", answer(fs::remove_file(file)));
                say("rw_rmdir", answer(fs::remove_dir(rw.join("sub"))));
                for (name, path) in [
                    ("sys_lib", "/usr/lib"),
                    ("sys_proc_self", "/proc/self/status"),
                    ("sys_nsswitch", "/etc/nsswitch.conf"),
                    ("sys_hosts", "/etc/hosts"),
                ] {
                    let r = if Path::new(path).is_dir() {
                        fs::read_dir(path).map(drop)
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
                    answer(
                        OpenOptions::new()
                            .write(true)
                            .truncate(true)
                            .open("/dev/null"),
                    ),
                );
                say("proc_other", answer(fs::read("/proc/1/cmdline")));
                say("etc_list", answer(fs::read_dir("/etc")));
                say("exec", answer(probe::run(Path::new("/usr/bin/true"))));
            }
            "system_calls" => {
                apply_if(&Policy::default());
                say("ptrace_cont", answer(probe::ptrace_cont(parent)));
                say("unshare", answer(probe::unshare_user_namespace()));
                say("clone_userns", answer(probe::clone_user_namespace()));
                say("clone3", answer(probe::clone3_empty()));
                say("keyctl", answer(probe::session_keyring()));
                say("io_uring", answer(probe::io_uring_setup()));
                say("perf", answer(probe::perf_event_open()));
                say("bpf", answer(probe::bpf()));
                say("userfaultfd", answer(probe::userfaultfd()));
                say("personality_query", answer(probe::personality(0xffff_ffff)));
                say("personality_no_aslr", answer(probe::personality(0x0040000)));
                let null = File::open("/dev/null").unwrap();
                say(
                    "tiocsti",
                    answer(probe::ioctl_byte(null.as_fd(), probe::TIOCSTI)),
                );
                say(
                    "tiocsti_high_bits",
                    answer(probe::ioctl_byte(null.as_fd(), probe::TIOCSTI | 1 << 32)),
                );
                say(
                    "unix_socket",
                    answer(probe::connect_unix(&dir.join("no-such-socket"))),
                );
                say("bus", answer(probe::connect_unix(&dir.join("bus"))));
                say("socketpair", answer(UnixStream::pair()));
                say(
                    "dgram_socketpair",
                    answer(std::os::unix::net::UnixDatagram::pair()),
                );
                say(
                    "thread",
                    answer(std::thread::Builder::new().spawn(|| ()).map(|h| h.join())),
                );
                let tcp = std::env::var("TCP").unwrap();
                say("tcp_connect", answer(TcpStream::connect(&tcp)));
                say("tcp_listen", answer(probe::listen_tcp()));
                match probe::listen_tcp_unbound() {
                    Ok(l) => {
                        say("tcp_listen_unbound", "ok");
                        // Whether something else can connect to it.
                        let port = l.local_addr().unwrap().port();
                        say(
                            "tcp_listen_unbound_reachable",
                            answer(TcpStream::connect(("127.0.0.1", port))),
                        );
                    }
                    Err(e) => say("tcp_listen_unbound", answer::<()>(Err(e))),
                }
                let udp = UdpSocket::bind("127.0.0.1:0")
                    .and_then(|s| s.send_to(b"x", std::env::var("UDP").unwrap().as_str()));
                say("udp_send", answer(udp));
                say("resolve_localhost", answer("localhost:1".to_socket_addrs()));
            }
            "other_processes" => {
                apply_if(&Policy::default());
                // Not in the control: it would attach to the parent until this child exits.
                if sandbox {
                    say("ptrace_seize_parent", answer(probe::ptrace_seize(parent)));
                }
                say(
                    "read_parent_memory",
                    answer(probe::read_process_memory(parent)),
                );
                say("take_parent_fd", answer(probe::take_descriptor(parent, 0)));
                say("signal_parent", answer(probe::signal(parent)));
                say("ready", "1");
                io::stdout().flush().unwrap();
                // The parent probes this process now, then writes a byte: standard input
                // (the helper's IPC socket, in Transom) still works.
                let mut byte = [0u8; 1];
                say("stdin", answer(io::stdin().read_exact(&mut byte)));
            }
            "descriptors" => {
                // An inherited-like descriptor (no close-on-exec, no owner), one of those
                // kept, and one this process owns (close-on-exec).
                let inherited = |path: &Path| {
                    let f = File::open(path).unwrap();
                    rustix::io::fcntl_setfd(&f, rustix::io::FdFlags::empty()).unwrap();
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
                say("owned_read", answer(owned.read_to_string(&mut s)));
                say("owned_fd", owned.as_raw_fd());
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
                say(
                    "abstract",
                    answer(probe::connect_abstract(&abstract_name(parent as u32))),
                );
            }
            "x32" => {
                apply_if(&Policy::default());
                say("reached", "1");
                io::stdout().flush().unwrap();
                #[cfg(target_arch = "x86_64")]
                say("x32_getpid", answer(probe::x32_getpid()));
            }
            "thread" => {
                let (tx, rx) = std::sync::mpsc::channel::<()>();
                let t = std::thread::spawn(move || rx.recv());
                say("before", state());
                match apply(&Policy::default()) {
                    Err(transom_view_sandbox::Error::Threads(n)) => {
                        say("apply", format!("threads:{n}"))
                    }
                    other => say("apply", format!("{other:?}")),
                }
                say("after", state());
                drop(tx);
                let _ = t.join();
            }
            "missing" => {
                say("before", state());
                let r = apply(&Policy {
                    read_write: vec![dir.join("missing")],
                    ..Policy::default()
                });
                say("apply", if r.is_err() { "error" } else { "ok" });
                if let Err(e) = r {
                    say("error", e);
                }
                say("after", state());
            }
            "keyring" => {
                apply_if(&Policy {
                    kernel_keyring: true,
                    ..Policy::default()
                });
                say("keyctl", answer(probe::session_keyring()));
            }
            "selftest" => {
                let args = [
                    "--home".into(),
                    OsString::from(dir.join("home")),
                    "--deny-read".into(),
                    dir.join("home/secret").into(),
                    "--deny-socket".into(),
                    dir.join("bus").into(),
                    "--tcp".into(),
                    std::env::var("TCP").unwrap().into(),
                ];
                let code = selftest::main(&Policy::default(), args);
                say("exit", format!("{code:?}"));
            }
            other => panic!("unknown scenario {other}"),
        }
    }

    // ---- the tests ----

    /// A folder listed only: its names and its subfolders', not its files.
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
        if !f.landlock() {
            return;
        }
        for name in CONFIG_FOLDER_WRITES {
            // Before ABI 2, landlock refuses any move or link to another folder with
            // EXDEV.
            let g = a.get(name);
            if g != format!("err:{}", libc::EXDEV) {
                a.refused(name);
            }
        }
        assert_eq!(a.get("planted"), "false");
    }

    fn folders_listed_only(f: &Fixture) {
        let control = f.run("listing", false);
        for name in ["list", "list_sub", "read", "outside_list"] {
            control.ok(name);
        }
        if !f.landlock() {
            return;
        }
        let a = f.run("listing", true);
        a.ok("list");
        a.ok("list_sub");
        a.refused("read");
        a.refused("outside_list");
    }

    fn files(f: &Fixture) {
        let control = f.run("files", false);
        for name in [
            "home_list",
            "home_read",
            "outside_create",
            "tmp_create",
            "rw_symlink",
        ] {
            control.ok(name);
        }
        let a = f.run("files", true);
        for name in [
            "ro_read",
            "rw_write",
            "rw_read",
            "rw_truncate",
            "rw_mkdir",
            "rw_list",
            "rw_remove",
            "rw_rmdir",
            "sys_lib",
            "sys_proc_self",
            "sys_urandom",
            "sys_null",
        ] {
            a.ok(name);
        }
        // Moving within a shared folder needs ABI 2 (before it, landlock refuses every
        // move to another folder).
        if f.abi.unwrap_or(0) >= 2 || !f.landlock() {
            a.ok("rw_rename");
        }
        for name in ["sys_nsswitch", "sys_hosts"] {
            let g = a.get(name);
            assert!(
                g == "ok" || g == format!("err:{}", libc::ENOENT),
                "{name}: {g}"
            );
        }
        if !f.landlock() {
            return;
        }
        assert!(
            a.get("report").starts_with("landlock ABI"),
            "{}",
            a.get("report")
        );
        for name in [
            "home_list",
            "home_read",
            "outside_create",
            "tmp_create",
            "ro_write",
            "rw_symlink",
            "proc_other",
            "etc_list",
            "exec",
        ] {
            a.refused(name);
        }
        if a.map.contains_key("real_home_list") {
            a.refused("real_home_list");
        }
    }

    fn system_calls(f: &Fixture) {
        let control = f.run("system_calls", false);
        // The kernel answers these itself when nothing refuses them.
        control.errno("ptrace_cont", libc::ESRCH);
        // Docker's seccomp profile already answers ENOSYS to clone3.
        let clone3 = control.get("clone3");
        assert!(
            clone3 == format!("err:{}", libc::EINVAL) || clone3 == format!("err:{}", libc::ENOSYS),
            "control: clone3 {clone3}"
        );
        control.errno("tiocsti", libc::ENOTTY);
        control.errno("tiocsti_high_bits", libc::ENOTTY);
        control.errno("unix_socket", libc::ENOENT);
        control.ok("bus");
        control.ok("dgram_socketpair");
        let a = f.run("system_calls", true);
        for name in [
            "ptrace_cont",
            "unshare",
            "clone_userns",
            "keyctl",
            "io_uring",
            "perf",
            "bpf",
            "userfaultfd",
            "personality_no_aslr",
            "tiocsti",
            "tiocsti_high_bits",
            "unix_socket",
            "bus",
            // Either end could connect() or sendto() another socket by path.
            "dgram_socketpair",
        ] {
            a.errno(name, libc::EPERM);
        }
        a.errno("clone3", libc::ENOSYS);
        for name in [
            "personality_query",
            "socketpair",
            "thread",
            "tcp_connect",
            "udp_send",
            "resolve_localhost",
        ] {
            a.ok(name);
        }
        // Refused by seccomp (listen), and with ABI 4 already by landlock (bind).
        control.ok("tcp_listen");
        control.ok("tcp_listen_unbound");
        control.ok("tcp_listen_unbound_reachable");
        a.refused("tcp_listen");
        a.errno("tcp_listen_unbound", libc::EPERM);
    }

    fn other_processes(f: &Fixture) {
        for sandbox in [false, true] {
            let mut child = f.spawn("other_processes", sandbox);
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            let mut out = String::new();
            loop {
                let mut line = String::new();
                if stdout.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                out.push_str(&line);
                if line.starts_with("ready=") {
                    break;
                }
            }
            // This process (same user) reading the child's memory: allowed (EFAULT at
            // address 0) unless the child isn't dumpable.
            let pid = child.id() as i32;
            let read_child = answer(probe::read_process_memory(pid));
            child.stdin.take().unwrap().write_all(b"x").unwrap();
            stdout.read_to_string(&mut out).unwrap();
            assert!(child.wait().unwrap().success());
            let a = Answers::parse(&out, "other_processes", sandbox);
            a.ok("stdin");
            if !sandbox {
                println!("  control: read the child's memory: {read_child}");
                continue;
            }
            for name in [
                "ptrace_seize_parent",
                "read_parent_memory",
                "take_parent_fd",
            ] {
                a.errno(name, libc::EPERM);
            }
            if f.abi.unwrap_or(0) >= 6 {
                a.errno("signal_parent", libc::EPERM);
            } else {
                a.ok("signal_parent");
            }
            // With CAP_SYS_PTRACE (root on the host, a privileged container) this
            // process may read the memory of any process.
            if can_trace_anything() {
                println!("  note: CAP_SYS_PTRACE here: the dumpable flag can't be checked");
            } else {
                assert_eq!(
                    read_child,
                    format!("err:{}", libc::EPERM),
                    "the child is dumpable"
                );
            }
        }
    }

    fn can_trace_anything() -> bool {
        rustix::thread::capabilities(None).is_ok_and(|c| {
            c.effective
                .contains(rustix::thread::CapabilitySet::SYS_PTRACE)
        })
    }

    fn descriptors(f: &Fixture) {
        let a = f.run("descriptors", true);
        assert_eq!(a.get("dropped_open"), "false");
        assert_eq!(a.get("kept_open"), "true");
        // Landlock doesn't take back what is already open: hence the closing.
        a.ok("owned_read");
        let control = f.run("descriptors", false);
        assert_eq!(control.get("dropped_open"), "true");
    }

    fn unix_sockets_when_listed(f: &Fixture) {
        let control = f.run("unix_sockets_when_listed", false);
        for name in ["device", "bus", "abstract"] {
            control.ok(name);
        }
        let a = f.run("unix_sockets_when_listed", true);
        a.ok("device");
        let abi = f.abi.unwrap_or(0);
        if abi >= 9 {
            assert_eq!(
                a.get("unix_sockets"),
                format!("{:?}", UnixSockets::OnlyListed)
            );
            a.errno("bus", libc::EACCES);
        } else {
            // The residual the report states: any path-named socket, the bus included.
            assert_eq!(a.get("unix_sockets"), format!("{:?}", UnixSockets::Any));
            a.ok("bus");
        }
        if abi >= 6 {
            a.errno("abstract", libc::EPERM);
        } else {
            a.ok("abstract");
        }
    }

    fn foreign_system_call_tables(f: &Fixture) {
        if !cfg!(target_arch = "x86_64") {
            return;
        }
        let control = f.run("x32", false);
        let g = control.get("x32_getpid");
        assert!(g == "ok" || g == format!("err:{}", libc::ENOSYS), "{g}");
        let mut child = f.spawn("x32", true);
        drop(child.stdin.take());
        let mut out = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        let status = child.wait().unwrap();
        assert!(out.contains("reached=1"), "{out}");
        assert!(!out.contains("x32_getpid="), "{out}");
        assert_eq!(status.signal(), Some(libc::SIGSYS), "{status}");
    }

    fn refuses_a_second_thread(f: &Fixture) {
        let a = f.run("thread", true);
        assert_eq!(a.get("apply"), "threads:2");
        assert_eq!(a.get("after"), a.get("before"), "apply changed the process");
    }

    fn a_missing_path_changes_nothing(f: &Fixture) {
        let a = f.run("missing", true);
        assert_eq!(a.get("apply"), "error");
        assert!(a.get("error").contains("missing"), "{}", a.get("error"));
        assert_eq!(a.get("after"), a.get("before"), "apply changed the process");
    }

    fn kernel_keyring_when_allowed(f: &Fixture) {
        // The same answer as without the sandbox (a container may refuse keyctl itself).
        let control = f.run("keyring", false);
        let a = f.run("keyring", true);
        assert_eq!(a.get("keyctl"), control.get("keyctl"));
    }

    fn selftest_passes(f: &Fixture) {
        if !f.landlock() {
            return;
        }
        let a = f.run("selftest", true);
        assert_eq!(
            a.get("exit"),
            format!("{:?}", std::process::ExitCode::SUCCESS)
        );
    }
}
