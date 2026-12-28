//! `nutflix-manager`: which node to show, then the sandbox, then the window.

use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui;
use nutflix_manager::app::{App, Target};
use nutflix_manager::sandbox::{self, Display};
use nutflix_manager::{harden, node, socket, tray};

const USAGE: &str = "\
usage: nutflix-manager [--socket PATH | --demo]

With no option it shows your own node if it is running, else the service node at
$XDG_RUNTIME_DIR/nutflixd/control.sock if there is one, else offers to start your own node.

  --socket PATH  the node whose control socket is PATH (for a remote node, forward its
                 socket with ssh -L to a directory only you can open)
  --demo         a node in memory, to look at the window with no node at all
";

fn main() -> ExitCode {
    // Before anything else, and before any thread.
    let mut hardened = harden::early();
    // What lists of processes show: once it has started itself again that would be `exe`.
    let _ = rustix::thread::set_name(c"nutflix-manager");
    let target = match target(std::env::args_os().skip(1).collect()) {
        Ok(Some(t)) => t,
        Ok(None) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("nutflix-manager: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let display = match Display::from_env(|name| std::env::var_os(name)) {
        Ok(display) => display,
        Err(e) => {
            eprintln!("nutflix-manager: {e}");
            return ExitCode::FAILURE;
        }
    };
    let socket = target.socket();
    // The own node, where it is not running, is offered to be started, which no sandboxed
    // program could do. So that window shows no node, and starts anew once there is one.
    let shows_a_node = match &target {
        Target::Own(_) => socket.as_deref().is_some_and(socket::listens),
        Target::Socket(_) | Target::Service(_) | Target::Demo => true,
    };
    // The icon opens a window with no option, so only such a one starts it and counts for it.
    let _open = match &target {
        Target::Own(_) | Target::Service(_) => {
            if shows_a_node {
                tray::start_icon();
            }
            runtime().and_then(|run| tray::window_opens(&run))
        }
        Target::Socket(_) | Target::Demo => None,
    };
    if shows_a_node {
        // Still the only thread: what this gives up, all that come after it give up too.
        hardened.sandbox = match sandbox::confine(&display, socket.as_deref()) {
            Ok(sandbox) => sandbox,
            Err(e) => {
                eprintln!("nutflix-manager: no window, since its sandbox failed: {e}");
                return ExitCode::FAILURE;
            }
        };
        tray::see_out();
    }
    let again = Arc::new(AtomicBool::new(false));
    let asked = Display::opens_again(|name| std::env::var_os(name)).then(|| again.clone());
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Nutflix Manager")
            .with_app_id("nutflix-manager")
            // Drawn by the window itself: winit's Wayland frame would run `dbus-send`.
            .with_decorations(false)
            .with_inner_size(nutflix_manager::app::SIZE)
            .with_min_inner_size([640.0, 400.0]),
        ..Default::default()
    };
    let run = eframe::run_native(
        "nutflix-manager",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, target, hardened, asked)))),
    );
    match run {
        Ok(()) if again.load(Ordering::Relaxed) => {
            // This very program, wherever its file is by now, in the same process.
            let e = Command::new("/proc/self/exe")
                .arg0("nutflix-manager")
                .exec();
            eprintln!("nutflix-manager: your node is up, and the window did not open again: {e}");
            ExitCode::FAILURE
        }
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("nutflix-manager: the window could not open: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The node the arguments name; `None` for `--help`.
fn target(args: Vec<std::ffi::OsString>) -> Result<Option<Target>, String> {
    let mut args = args.into_iter();
    let chosen = match args.next() {
        None => None,
        Some(a) if a == "--help" || a == "-h" => return Ok(None),
        Some(a) if a == "--demo" => Some(Target::Demo),
        Some(a) if a == "--socket" => {
            let path = PathBuf::from(args.next().ok_or("--socket needs a path")?);
            if !path.is_absolute() {
                return Err("--socket needs an absolute path".into());
            }
            Some(Target::Socket(path))
        }
        Some(a) => {
            return Err(format!(
                "unknown argument {}",
                nutflix_manager::text::line(&a.to_string_lossy(), 40)
            ));
        }
    };
    if args.next().is_some() {
        return Err("one option at most".into());
    }
    if let Some(t) = chosen {
        return Ok(Some(t));
    }
    Target::pick(node::app_path(), runtime().as_deref()).map(Some)
}

fn runtime() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
}
