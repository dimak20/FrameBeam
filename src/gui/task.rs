//! A copy of this program that streams or plays, started by the window with buttons.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use eframe::egui;

use crate::lang::{self, LANG_ENV, t};
use crate::net::CHAT_PREFIX;
use crate::{LINK_ENV, link_prefix};

/// How many chat messages to remember.
const CHAT_HISTORY: usize = 200;

#[derive(Clone, Default)]
pub struct Output {
    pub link: Option<String>,
    pub status: String,
    pub event: String,
    /// Lines like `name: text`.
    pub chat: Vec<String>,
    /// How many there have been in total.
    pub chat_count: usize,
    error: String,
}

/// A running copy of the program.
pub struct Task {
    /// `Option` lets us hand the process over to another thread when stopping.
    process: Option<Child>,
    output: Arc<Mutex<Output>>,
}

impl Task {
    pub fn start(args: &[String], link: Option<String>, ctx: &egui::Context) -> Result<Self> {
        let streaming = link.is_none();
        let mut command = Command::new(std::env::current_exe()?);
        command.args(args).stderr(Stdio::piped());
        command.env(LANG_ENV, lang::current().code());
        if streaming {
            command.stdin(Stdio::piped()).stdout(Stdio::piped());
        } else {
            // The player must outlive this window, so we keep no pipes to it.
            command.stdin(Stdio::null()).stdout(Stdio::null());
        }
        // The link goes through the environment: arguments are visible to other users.
        if let Some(link) = link {
            command.env(LINK_ENV, link);
        }
        let mut process =
            command.spawn().with_context(|| t!("failed to start", "не удалось запустить"))?;

        let output = Arc::new(Mutex::new(Output::default()));
        if let Some(stdout) = process.stdout.take() {
            let (output, ctx) = (output.clone(), ctx.clone());
            let prefix = link_prefix();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    let mut output = output.lock().unwrap();
                    // The chat goes first: people may write anything there.
                    if let Some(message) = line.strip_prefix(CHAT_PREFIX) {
                        output.chat.push(message.to_owned());
                        output.chat_count += 1;
                        if output.chat.len() > CHAT_HISTORY {
                            output.chat.remove(0);
                        }
                    } else if let Some(link) = line.strip_prefix(prefix) {
                        output.link = Some(link.to_owned());
                    } else if line.contains(" | ") {
                        output.status = line;
                    } else {
                        output.event = line;
                    }
                    ctx.request_repaint();
                }
            });
        }
        if let Some(mut stderr) = process.stderr.take() {
            let output = output.clone();
            std::thread::spawn(move || {
                let mut text = Vec::new();
                let _ = stderr.read_to_end(&mut text);
                output.lock().unwrap().error = String::from_utf8_lossy(&text).trim().to_owned();
            });
        }
        Ok(Self { process: Some(process), output })
    }

    pub fn output(&self) -> Output {
        self.output.lock().unwrap().clone()
    }

    /// Gives a command to a running stream, see `obey` in windows_app.rs.
    pub fn command(&mut self, line: &str) {
        // If the stream has just ended, `finished` will tell about it.
        if let Some(stdin) = self.process.as_mut().and_then(|process| process.stdin.as_mut()) {
            let _ = writeln!(stdin, "{line}");
        }
    }

    /// If the program has exited, returns the error text (empty if all is well).
    pub fn finished(&mut self) -> Option<String> {
        let status = self.process.as_mut()?.try_wait().ok()??;
        if status.success() {
            return Some(String::new());
        }
        // The thread that reads the error may be slightly late.
        std::thread::sleep(Duration::from_millis(50));
        let error = self.output.lock().unwrap().error.clone();
        Some(if error.is_empty() {
            t!("the program exited: {status}", "программа завершилась: {status}")
        } else {
            error
        })
    }
}

/// Dropping the task stops the stream.
impl Drop for Task {
    fn drop(&mut self) {
        let Some(mut process) = self.process.take() else { return };
        // A closed stdin tells the streamer to stop. The player was not given a stdin,
        // the user closes its window themselves.
        if process.stdin.take().is_some() {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(5));
                // If it has not said goodbye by now, terminate it by force.
                let _ = process.kill();
                let _ = process.wait();
            });
        }
    }
}
