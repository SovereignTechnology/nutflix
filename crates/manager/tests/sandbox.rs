//! The window's sandbox, tried from inside: a thread gives up what the window does, then tries
//! what a window that was taken over would. It holds for that thread alone, so the test beside
//! it still can.
//!
//! What is refused depends on the kernel's version of Landlock. Where it has none, files and
//! other programs cannot be tried, and the test says so; with `NUTFLIX_NEEDS_LANDLOCK` set, it
//! fails there.

use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::fd::OwnedFd;
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;

use rustix::net::{AddressFamily, Protocol, SocketType, ipproto};

use nutflix_manager::sandbox::{Display, Sandbox, confine};
use nutflix_manager::socket::Client;

/// A user's directory, gone with the test.
struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("nutflix-sandbox-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        nutflix_manager::node::private_dir(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, "a secret").unwrap();
        path
    }

    fn socket(&self, name: &str) -> (PathBuf, UnixListener) {
        let path = self.0.join(name);
        let listener = UnixListener::bind(&path).unwrap();
        (path, listener)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Run `tries` in a thread of its own, confined as a window on `display` over `socket` is. It
/// is given the version of Landlock that holds it.
fn inside(display: &Display, socket: &Path, tries: impl FnOnce(u8) + Send) {
    std::thread::scope(|s| {
        s.spawn(|| {
            let sandbox = confine(display, Some(socket)).unwrap();
            let Sandbox::On {
                landlock, calls, ..
            } = sandbox
            else {
                panic!("{sandbox:?}");
            };
            assert!(calls, "the filter on calls is refused");
            if landlock == 0 {
                let needed = std::env::var_os("NUTFLIX_NEEDS_LANDLOCK").is_some();
                assert!(!needed, "this kernel has no Landlock");
                eprintln!("NOT TRIED: this kernel has no Landlock");
            }
            eprintln!("tried under Landlock {landlock}: {}", sandbox.describe());
            tries(landlock);
        });
    });
}

/// That the kernel refused it, and not for another reason.
#[track_caller]
fn refused<T: std::fmt::Debug>(what: &str, r: std::io::Result<T>) {
    let e = r.expect_err(what);
    assert_eq!(e.kind(), ErrorKind::PermissionDenied, "{what}: {e}");
}

/// Ways off this computer, or to its network's settings, that are neither TCP nor UDP.
const OTHER_WAYS: [(&str, AddressFamily, SocketType, Option<Protocol>); 4] = [
    (
        "multipath TCP",
        AddressFamily::INET,
        SocketType::STREAM,
        Some(ipproto::MPTCP),
    ),
    (
        "ping",
        AddressFamily::INET6,
        SocketType::DGRAM,
        Some(ipproto::ICMPV6),
    ),
    ("netlink", AddressFamily::NETLINK, SocketType::RAW, None),
    (
        "the host of a VM",
        AddressFamily::VSOCK,
        SocketType::STREAM,
        None,
    ),
];

fn socket_of(
    family: AddressFamily,
    kind: SocketType,
    protocol: Option<Protocol>,
) -> std::io::Result<OwnedFd> {
    Ok(rustix::net::socket(family, kind, protocol)?)
}

/// [`refused`], but for the build with a screen reader's support, which needs such a socket.
#[track_caller]
fn refused_by_default<T: std::fmt::Debug>(what: &str, r: std::io::Result<T>) {
    if cfg!(feature = "a11y") {
        r.expect(what);
    } else {
        refused(what, r);
    }
}

#[test]
fn it_reads_the_system_s_files_and_none_of_the_user_s_and_changes_nothing() {
    let home = Home::new("files");
    let key = home.file("node.key");
    let authority = home.file(".Xauthority");
    let (socket, _node) = home.socket("control.sock");
    let display = Display::X11 {
        socket: home.0.join("X0"),
        authority: Some(authority.clone()),
    };
    // Open before, as the lock is that says a window is open: that stays so.
    let lock = File::open(&key).unwrap();
    inside(&display, &socket, |abi| {
        refused("start a program", Command::new("/bin/true").status());
        if abi == 0 {
            return;
        }
        refused("read a key", fs::read(&key));
        refused("list a home", fs::read_dir(&home.0));
        refused("read /etc/passwd", fs::read("/etc/passwd"));
        refused(
            "read by way of /proc",
            fs::read(format!("/proc/self/root{}", key.display())),
        );
        refused("write a file", OpenOptions::new().write(true).open(&key));
        refused("make a file", File::create(home.0.join("new")));
        refused("make a directory", fs::create_dir(home.0.join("dir")));
        refused("delete a file", fs::remove_file(&key));
        refused("move a file", fs::rename(&key, home.0.join("moved")));
        refused("link a file", fs::hard_link(&key, home.0.join("link")));
        if abi >= 3 {
            let path = std::ffi::CString::new(key.to_str().unwrap()).unwrap();
            let r = rustix::fs::open(
                &*path,
                rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::TRUNC,
                rustix::fs::Mode::empty(),
            );
            refused("empty a file", r.map_err(Into::into));
        }

        assert!(fs::read_dir("/usr").unwrap().next().is_some());
        assert!(!fs::read("/proc/self/maps").unwrap().is_empty());
        assert_eq!(fs::read(&authority).unwrap(), b"a secret", "for X11 alone");
        refused(
            "change it",
            OpenOptions::new().append(true).open(&authority),
        );
        assert_eq!(lock.metadata().unwrap().len(), 8);
        // To look whether a file is there is no read: the window checks its socket's directory.
        assert!(key.exists() && fs::symlink_metadata(&home.0).unwrap().is_dir());
    });
    assert_eq!(fs::read(&key).unwrap(), b"a secret");
    assert!(Command::new("/bin/true").status().unwrap().success());
}

/// So a node that starts again, or `ssh -L` that does, is reached by the window there is.
#[test]
fn it_reaches_a_node_that_made_its_socket_anew_in_a_directory_of_its_own() {
    let home = Home::new("anew");
    let (screen, _display) = home.socket("display");
    let own = Home::new("anew-own");
    let (socket, node) = own.socket("control.sock");
    own.file("control.lock");
    let (gone, is_gone) = std::sync::mpsc::channel();
    let (back, is_back) = std::sync::mpsc::channel();
    let at = &socket;
    std::thread::scope(|s| {
        // The node, outside the sandbox.
        s.spawn(move || {
            is_gone.recv().unwrap();
            drop(node);
            fs::remove_file(at).unwrap();
            back.send(UnixListener::bind(at).unwrap()).unwrap();
        });
        inside(&Display::Wayland(Some(screen)), at, move |_| {
            UnixStream::connect(at).unwrap();
            gone.send(()).unwrap();
            let _node = is_back.recv().unwrap();
            UnixStream::connect(at).unwrap();
        });
    });
}

#[test]
fn it_reaches_the_node_and_the_display_and_no_one_else() {
    let home = Home::new("reach");
    let (socket, _node) = home.socket("control.sock");
    let (screen, _display) = home.socket("display");
    let (bus, _bus) = home.socket("bus");
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let there = tcp.local_addr().unwrap();
    let name = format!("nutflix-sandbox-{}", std::process::id());
    let name = SocketAddr::from_abstract_name(name).unwrap();
    let _hidden = UnixListener::bind_addr(&name).unwrap();
    // All of it can be reached from outside.
    for path in [&socket, &screen, &bus] {
        UnixStream::connect(path).unwrap();
    }
    TcpStream::connect(there).unwrap();
    UnixStream::connect_addr(&name).unwrap();
    UdpSocket::bind("127.0.0.1:0").unwrap();
    for (what, family, kind, protocol) in OTHER_WAYS {
        // Some a kernel is built without.
        if let Err(e) = socket_of(family, kind, protocol) {
            eprintln!("not here, sandbox or none: {what}: {e}");
        }
    }

    let on_x11 = Display::X11 {
        socket: screen.clone(),
        authority: None,
    };
    for display in [Display::Wayland(Some(screen.clone())), on_x11] {
        let x11 = matches!(display, Display::X11 { .. });
        inside(&display, &socket, |abi| {
            UnixStream::connect(&socket).unwrap();
            UnixStream::connect(&screen).unwrap();
            refused("connect over TCP", TcpStream::connect(there));
            refused("listen on TCP", TcpListener::bind("127.0.0.1:0"));
            refused("send over UDP", UdpSocket::bind("127.0.0.1:0"));
            for (what, family, kind, protocol) in OTHER_WAYS {
                refused(what, socket_of(family, kind, protocol));
            }
            if abi >= 6 {
                let by_name = UnixStream::connect_addr(&name);
                if x11 {
                    // The library that connects to the display tries one first, and needs to.
                    by_name.unwrap();
                } else {
                    refused_by_default("reach a socket by an abstract name", by_name);
                }
                let parent = rustix::process::getppid().unwrap();
                refused(
                    "signal another program",
                    rustix::process::test_kill_process(parent).map_err(Into::into),
                );
            }
            if abi >= 9 {
                refused_by_default("reach the session bus", UnixStream::connect(&bus));
                if !cfg!(feature = "a11y") {
                    // As it is with the node's, once that is made anew beside others' as here.
                    let said = Client::connect(&bus).err().unwrap().to_string();
                    assert!(said.contains("open it again"), "{said}");
                }
            }
        });
    }
}
