//! Runs adb so that a phone on a USB cable can reach this PC.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(8);

pub struct Adb(pub PathBuf);

impl Adb {
    /// Forwards `port` from every phone to this PC; false if adb cannot start.
    pub fn reverse(&self, port: u16) -> bool {
        let Ok(list) = self.run(&["devices"]) else {
            return false;
        };
        let forward = format!("tcp:{port}");
        for serial in list
            .lines()
            .filter_map(|line| line.trim_end().strip_suffix("\tdevice"))
        {
            // The phone may have been unplugged since; the next round sees it.
            let _ = self.run(&["-s", serial, "reverse", &forward, &forward]);
        }
        true
    }

    /// The output of one adb command.
    pub fn run(&self, args: &[&str]) -> std::io::Result<String> {
        let mut command = Command::new(&self.0);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000); // CREATE_NO_WINDOW
        let mut child = command.spawn()?;
        // The first command starts adb's background process, which keeps our end
        // of the pipe open for days. So reading ends with the command, not with
        // the pipe.
        let (sender, chunks) = mpsc::channel();
        if let Some(mut out) = child.stdout.take() {
            thread::spawn(move || {
                let mut buf = [0; 4096];
                while let Ok(n @ 1..) = out.read(&mut buf) {
                    if sender.send(buf[..n].to_vec()).is_err() {
                        return;
                    }
                }
            });
        }
        wait(&mut child, TIMEOUT)?;
        let mut output = Vec::new();
        while let Ok(chunk) = chunks.recv_timeout(Duration::from_millis(200)) {
            output.extend(chunk);
        }
        Ok(String::from_utf8_lossy(&output).into_owned())
    }
}

/// Waits for the process and stops it when it takes too long.
fn wait(child: &mut Child, limit: Duration) -> std::io::Result<()> {
    let end = Instant::now() + limit;
    while child.try_wait()?.is_none() {
        if Instant::now() > end {
            child.kill()?;
            child.wait()?;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}
