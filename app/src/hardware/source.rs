// SPDX-License-Identifier: GPL-3.0-only
//
// Where the readings come from. Tests point it at a made-up tree and switch
// the commands off.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);

pub struct Source {
    root: PathBuf,
    commands: bool,
}

impl Source {
    pub fn system() -> Source {
        Source {
            root: PathBuf::from("/"),
            commands: true,
        }
    }

    #[cfg(test)]
    pub fn fixture(root: PathBuf) -> Source {
        Source {
            root,
            commands: false,
        }
    }

    pub fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    /// File contents without surrounding space and NULs; empty if unreadable.
    pub fn read(&self, relative: &str) -> String {
        std::fs::read(self.path(relative))
            .map(|raw| {
                let text = String::from_utf8_lossy(&raw).replace('\0', " ");
                text.trim().to_string()
            })
            .unwrap_or_default()
    }

    pub fn number(&self, relative: &str) -> Option<i64> {
        self.read(relative).parse().ok()
    }

    /// Names in a directory, sorted; empty if there is none.
    pub fn list(&self, relative: &str) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.path(relative))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// The last part of a symlink's target, e.g. the driver of a device.
    pub fn link_name(&self, relative: &str) -> String {
        std::fs::read_link(self.path(relative))
            .ok()
            .and_then(|target| target.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default()
    }

    /// Standard output of a query command; empty if it is missing, fails or
    /// takes too long.
    pub fn run(&self, program: &str, args: &[&str]) -> String {
        if !self.commands {
            return String::new();
        }
        run_with_timeout(program, args, COMMAND_TIMEOUT).unwrap_or_default()
    }
}

fn run_with_timeout(program: &str, args: &[&str], limit: Duration) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut pipe = child.stdout.take()?;
    // Read alongside: a full pipe would otherwise stall the command.
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        pipe.read_to_end(&mut out).map(|_| out)
    });
    let deadline = Instant::now() + limit;
    let succeeded = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let out = reader.join().ok()?.ok()?;
    succeeded.then(|| String::from_utf8_lossy(&out).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_give_output_or_nothing() {
        let source = Source::system();
        assert_eq!(source.run("echo", &["hi"]), "hi");
        assert_eq!(source.run("false", &[]), "");
        assert_eq!(source.run("/nonexistent/program", &[]), "");
    }

    #[test]
    fn a_hanging_command_is_stopped() {
        let started = Instant::now();
        assert_eq!(
            run_with_timeout("sleep", &["30"], Duration::from_millis(100)),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
