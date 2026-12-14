//! A private D-Bus daemon, and Python services on it. Needs dbus-daemon, and python3 with aiovelib and dbus-fast or dbus-next on
//! PYTHONPATH.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;
use zbus::blocking::Connection;

pub struct Bus {
    daemon: Child,
    pub address: String,
}

impl Bus {
    pub fn start() -> Self {
        let mut daemon = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address", "--address=unix:tmpdir=/tmp"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon");
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap()).read_line(&mut address).unwrap();
        Bus {
            daemon,
            address: address.trim().to_string(),
        }
    }

    pub fn connect(&self) -> Connection {
        zbus::blocking::connection::Builder::address(self.address.as_str())
            .unwrap()
            .method_timeout(velib::METHOD_TIMEOUT)
            .build()
            .unwrap()
    }

    /// Runs a Python script from this folder on the bus, once it printed "ready".
    pub fn python(&self, script: &str, args: &[&str]) -> Script {
        let path = format!("{}/tests/{script}", env!("CARGO_MANIFEST_DIR"));
        let mut child = Command::new("python3")
            .arg(path)
            .args(args)
            .env("DBUS_SESSION_BUS_ADDRESS", &self.address)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("python3");
        let (tx, lines) = channel();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || stdout.lines().map_while(Result::ok).try_for_each(|l| tx.send(l)));
        let stdin = child.stdin.take().unwrap();
        let started = Script { child, stdin, lines };
        assert_eq!(started.line(), "ready", "{script} didn't start");
        started
    }

    /// Runs busctl on the bus; its output, or its error.
    pub fn busctl(&self, args: &[&str]) -> String {
        let out = Command::new("busctl")
            .arg(format!("--address={}", self.address))
            .args(args)
            .output()
            .expect("busctl");
        let out = if out.status.success() { out.stdout } else { out.stderr };
        String::from_utf8(out).unwrap().trim().to_string()
    }
}

impl Bus {
    /// Runs localsettings (`$LOCALSETTINGS`, the folder of localsettings) on the bus, with its settings in a new folder, once it is on the
    /// bus.
    pub fn localsettings(&self) -> Script {
        let script = std::env::var("LOCALSETTINGS").expect("LOCALSETTINGS: the localsettings folder") + "/localsettings.py";
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = format!("{}/settings-{}-{n}", env!("CARGO_TARGET_TMPDIR"), std::process::id());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut child = Command::new("python3")
            .args([script.as_str(), "--no-delay", "--path", &dir])
            .env("DBUS_SESSION_BUS_ADDRESS", &self.address)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("python3");
        let conn = self.connect();
        let up = || velib::blocking::services(&conn, "com.victronenergy.settings").unwrap();
        assert!(eventually_for(10, || !up().is_empty()), "localsettings didn't start");
        let stdin = child.stdin.take().unwrap();
        Script {
            child,
            stdin,
            lines: channel().1,
        }
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
    }
}

pub struct Script {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

impl Script {
    /// Sends the script a line, such as values to change.
    pub fn send(&mut self, line: &str) {
        writeln!(self.stdin, "{line}").unwrap();
    }

    /// Stops the script, as a service stuck in its main loop: it no longer answers calls.
    pub fn freeze(&self) {
        let pid = self.child.id().to_string();
        assert!(Command::new("kill").args(["-STOP", &pid]).status().unwrap().success());
    }

    /// The next line the script prints, within 5 s.
    pub fn line(&self) -> String {
        self.lines.recv_timeout(Duration::from_secs(5)).expect("a line")
    }
}

impl Drop for Script {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Waits up to 2 s for `f` to hold.
pub fn eventually(f: impl FnMut() -> bool) -> bool {
    eventually_for(2, f)
}

pub fn eventually_for(seconds: u32, mut f: impl FnMut() -> bool) -> bool {
    for _ in 0..seconds * 20 {
        if f() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}
