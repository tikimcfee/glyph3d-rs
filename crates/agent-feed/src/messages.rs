//! Who sent whom a message, from this host's command log (`agent history --json`,
//! 2026-11-28), for the wall's graph (`wall_core::graph`).
//!
//! gomuxai records every command run on a host, with the agent that ran it,
//! so an `agent send <to> <text>` (or `agent queue`) there names its sender, its
//! target and its text. The log is the sending host's alone: a message another
//! host sent is in that host's log, not this one's, until gomuxai's export
//! stream carries messages too. [`MessagePoller`] reads the newest entries every
//! few seconds and hands on the sends it has not seen, the first read's as a
//! backlog (they happened before the wall looked) and every later one as live.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::Deserialize;

use crate::cli::AgentCli;

/// How often the log is read.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(3);

/// How many of the newest log entries each read asks for.
pub const HISTORY_LINES: usize = 300;

/// One `agent history --json` entry, as far as a message needs it.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct HistoryEntry {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub started_at: String,
    #[serde(default)]
    pub host: String,
    /// The agent that ran it; absent for a person.
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub exit_code: i32,
}

/// One message an agent sent another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentMessage {
    /// The log entry's id (rising on its host).
    pub id: u64,
    /// The sender, `name@host`.
    pub from: String,
    /// The target as the sender named it (`name`, or `name@host`).
    pub to: String,
    pub text: String,
    /// When it was sent (`2026-11-28T17:11:43.884Z`).
    pub at: String,
}

/// The flags of `send` and `queue` (and the global ones) that take a value.
const VALUE_FLAGS: &[&str] = &[
    "--key",
    "--supersede",
    "--urgency",
    "--from",
    "--backend",
    "--backend-config",
    "--termd-ns",
];

/// The message a log entry records, if it is a send or a queue that worked
/// and an agent (or `queue --from`) sent it.
pub fn message_of(e: &HistoryEntry) -> Option<SentMessage> {
    let (verb, rest) = e.args.split_first()?;
    if !matches!(verb.as_str(), "send" | "queue") || e.exit_code != 0 {
        return None;
    }
    let mut from = e.agent.clone().filter(|a| !a.is_empty() && a != "-");
    let mut words = Vec::new();
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        if let Some((flag, value)) = a.split_once('=').filter(|(f, _)| f.starts_with("--")) {
            if flag == "--from" {
                from = Some(value.to_string());
            }
        } else if VALUE_FLAGS.contains(&a.as_str()) {
            let value = it.next();
            if a == "--from" {
                from = value.cloned();
            }
        } else if a.starts_with('-') && a.len() > 1 {
            // A switch: --now, --force, --json, -q.
        } else {
            words.push(a.as_str());
        }
    }
    let (to, text) = words.split_first()?;
    let from = from?;
    let from = if from.contains('@') || e.host.is_empty() { from } else { format!("{from}@{}", e.host) };
    Some(SentMessage {
        id: e.id,
        from,
        to: (*to).to_string(),
        text: text.join(" "),
        at: e.started_at.clone(),
    })
}

/// Run `agent history --json` once: the messages in its newest `lines` entries, oldest first.
pub fn read_messages(cli: &AgentCli, lines: usize) -> Result<Vec<SentMessage>, String> {
    let n = lines.to_string();
    let args = ["history", "--json", "-q", "-n", n.as_str()];
    let stdout = cli.run(&args)?;
    let entries: Vec<HistoryEntry> = serde_json::from_slice(&stdout)
        .map_err(|e| format!("`{}` printed invalid JSON: {e}", cli.describe(&args)))?;
    let mut out: Vec<SentMessage> = entries.iter().filter_map(message_of).collect();
    out.sort_by_key(|m| m.id);
    Ok(out)
}

#[derive(Default)]
struct Inbox {
    /// The highest log id handed on; `None` before the first read.
    seen: Option<u64>,
    pending: Vec<(SentMessage, bool)>,
    error: Option<String>,
}

impl Inbox {
    /// Take in one read: what is new, the first read's as a backlog. Whether anything was.
    fn take(&mut self, read: Vec<SentMessage>) -> bool {
        let live = self.seen.is_some();
        let floor = self.seen.unwrap_or(0);
        let mut any = false;
        for m in read {
            if self.seen.is_some() && m.id <= floor {
                continue;
            }
            self.seen = Some(self.seen.unwrap_or(0).max(m.id));
            self.pending.push((m, live));
            any = true;
        }
        if self.seen.is_none() {
            // A first read with no message in it: everything after it is live.
            self.seen = Some(0);
        }
        any
    }
}

/// Reads this host's command log on a background thread and keeps the sends
/// it has not handed on, for [`Self::drain`].
pub struct MessagePoller {
    inbox: Arc<Mutex<Inbox>>,
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl MessagePoller {
    /// Start reading every `interval`, calling `wake` when there are new messages.
    pub fn start<F>(cli: AgentCli, interval: Duration, wake: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let (inbox_bg, stop_bg) = (Arc::clone(&inbox), Arc::clone(&stop));
        let every = interval.max(Duration::from_millis(5));
        let handle = thread::Builder::new()
            .name("agent-feed-messages".to_string())
            .spawn(move || loop {
                let read = read_messages(&cli, HISTORY_LINES);
                let woke = {
                    let mut ib = inbox_bg.lock().expect("message inbox poisoned");
                    match read {
                        Ok(msgs) => {
                            ib.error = None;
                            ib.take(msgs)
                        }
                        Err(e) => {
                            ib.error = Some(e);
                            false
                        }
                    }
                };
                if woke {
                    wake();
                }
                let (lock, cvar) = &*stop_bg;
                let guard = lock.lock().expect("message poller mutex poisoned");
                let (stopped, _) = cvar
                    .wait_timeout_while(guard, every, |s| !*s)
                    .expect("message poller condvar poisoned");
                if *stopped {
                    return;
                }
            })
            .expect("spawning agent-feed-messages thread must succeed");
        Self { inbox, stop, thread: Mutex::new(Some(handle)) }
    }

    /// The messages read since the last drain, oldest first, each with whether
    /// it arrived live (`false`: from the first read's backlog).
    pub fn drain(&self) -> Vec<(SentMessage, bool)> {
        std::mem::take(&mut self.inbox.lock().expect("message inbox poisoned").pending)
    }

    /// Why the last read failed, if it did.
    pub fn error(&self) -> Option<String> {
        self.inbox.lock().expect("message inbox poisoned").error.clone()
    }
}

impl Drop for MessagePoller {
    /// Tells the thread to stop and lets it go without waiting: it may be in the
    /// middle of a read, and the window thread drops this.
    fn drop(&mut self) {
        let (lock, cvar) = &*self.stop;
        *lock.lock().expect("message poller mutex poisoned") = true;
        cvar.notify_all();
        drop(self.thread.lock().expect("message poller thread poisoned").take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u64, agent: Option<&str>, args: &[&str]) -> HistoryEntry {
        HistoryEntry {
            id,
            started_at: format!("2026-11-28T17:11:{id:02}.000Z"),
            host: "laptop-2".to_string(),
            agent: agent.map(str::to_string),
            args: args.iter().map(|a| (*a).to_string()).collect(),
            exit_code: 0,
        }
    }

    #[test]
    fn a_send_names_its_sender_target_and_text_past_its_flags() {
        // As the real log prints one (2026-11-28, `agent history --json`).
        let real: Vec<HistoryEntry> = serde_json::from_str(
            r#"[{"id":68605,"started_at":"2026-11-28T17:11:43.884Z","duration_ms":438,"host":"laptop-2","agent":"m2-lead","cwd":"/src","args":["send","rmuxai-lead@workstation","m2-lead: build it on Zenoh"],"exit_code":0,"build":"e8cc345"},
                {"id":68606,"started_at":"2026-11-28T17:11:45.75Z","duration_ms":1282,"host":"laptop-2","cwd":"/src","args":["manage","view","--json"],"exit_code":0,"build":"e8cc345"}]"#,
        )
        .unwrap();
        let m = message_of(&real[0]).unwrap();
        assert_eq!(
            (m.id, m.from.as_str(), m.to.as_str(), m.text.as_str(), m.at.as_str()),
            (68605, "m2-lead@laptop-2", "rmuxai-lead@workstation", "m2-lead: build it on Zenoh", "2026-11-28T17:11:43.884Z")
        );
        assert_eq!(message_of(&real[1]), None);

        let flagged = entry(7, Some("lead"), &["send", "--now", "--key", "menu", "helper", "look", "again"]);
        let m = message_of(&flagged).unwrap();
        assert_eq!((m.to.as_str(), m.text.as_str()), ("helper", "look again"));
        let queued = entry(8, None, &["queue", "builder", "--from", "coordinator", "fix it"]);
        assert_eq!(message_of(&queued).unwrap().from, "coordinator@laptop-2");
        let queued_eq = entry(9, None, &["queue", "--from=lead@hub", "builder", "x"]);
        assert_eq!(message_of(&queued_eq).unwrap().from, "lead@hub");
        // A person's send names no agent to draw from; a failed one sent nothing.
        assert_eq!(message_of(&entry(10, None, &["send", "helper", "hi"])), None);
        let mut failed = entry(11, Some("lead"), &["send", "helper", "hi"]);
        failed.exit_code = 1;
        assert_eq!(message_of(&failed), None);
        assert_eq!(message_of(&entry(12, Some("lead"), &["send"])), None);
    }

    #[test]
    fn the_first_read_is_a_backlog_and_each_later_one_hands_on_only_what_is_new() {
        let m = |id: u64| message_of(&entry(id, Some("lead"), &["send", "ui", "hi"])).unwrap();
        let mut inbox = Inbox::default();
        assert!(inbox.take(vec![m(3), m(5)]));
        assert!(!inbox.take(vec![m(3), m(5)]), "nothing new");
        assert!(inbox.take(vec![m(5), m(6)]));
        let got: Vec<(u64, bool)> = inbox.pending.iter().map(|(m, live)| (m.id, *live)).collect();
        assert_eq!(got, [(3, false), (5, false), (6, true)]);

        // A host with no message yet: the first one it sees is live.
        let mut quiet = Inbox::default();
        assert!(!quiet.take(Vec::new()));
        assert!(quiet.take(vec![m(1)]));
        assert!(quiet.pending[0].1);
    }
}
