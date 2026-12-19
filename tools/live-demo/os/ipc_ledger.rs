//! Zero-Chrome Headless IPC Ledger (`ipc_ledger`)
//!
//! Pure background resident service (`init` + `on_event` — ZERO `hud()` chrome).
//! Demonstrates first-class non-visual resident programs in Stage's OS runtime:
//! receives 0-frame in-memory `EVENT_IPC` messages from peer resident programs
//! (`os_launcher`, `stagectl live send`, `stagectl live eval`), keeps a bounded
//! in-memory audit ring, surfaces concise notices, and stays managed cleanly from
//! Stage's native Sidebar `Apps` tab.

use glyph_live_api::{
    event_kind, event_payload, event_sender, event_topic, notice, program_count, redraw, reply,
    Host, LiveCtx, EVENT_COMMAND, EVENT_HIT, EVENT_IPC,
};

const MAX_LOG_ENTRIES: usize = 16;
const EMERALD: [f32; 4] = [0.24, 0.88, 0.62, 1.0];

pub struct LedgerEntry {
    pub seq: u32,
    pub sender: String,
    pub topic: String,
    pub payload: String,
}

pub struct LedgerState {
    pub ipc_count: u32,
    pub entries: Vec<LedgerEntry>,
}

pub fn init() -> Box<LedgerState> {
    Box::new(LedgerState {
        ipc_count: 0,
        entries: Vec::new(),
    })
}

pub fn on_event(st: &mut LedgerState, h: Host<LiveCtx>) {
    let kind = event_kind(h);
    if kind == EVENT_IPC {
        let sender_buf = event_sender(h);
        let topic_buf = event_topic(h);
        let payload_buf = event_payload(h);
        let sender = sender_buf.as_str().to_owned();
        let topic = topic_buf.as_str().to_owned();
        let payload = payload_buf.as_str().to_owned();

        st.ipc_count += 1;
        if st.entries.len() >= MAX_LOG_ENTRIES {
            st.entries.remove(0);
        }
        st.entries.push(LedgerEntry {
            seq: st.ipc_count,
            sender: sender.clone(),
            topic: topic.clone(),
            payload: payload.clone(),
        });

        redraw(h);
        notice(h, &format!("IPC {sender} [{topic}]"), EMERALD);
        reply(
            h,
            &format!(
                "ledger rx#{} from={sender} topic={topic} payload={payload}",
                st.ipc_count
            ),
        );
        return;
    }

    if kind != EVENT_HIT && kind != EVENT_COMMAND {
        return;
    }
    let payload_buf = event_payload(h);
    let cmd = payload_buf.as_str().trim();
    match cmd {
        "status" => {
            if let Some(last) = st.entries.last() {
                reply(
                    h,
                    &format!(
                        "programs={} ipc_rx={} last_sender={} last_topic={} last_payload={}",
                        program_count(h),
                        st.ipc_count,
                        last.sender,
                        last.topic,
                        last.payload
                    ),
                );
            } else {
                reply(h, &format!("programs={} ipc_rx=0", program_count(h)));
            }
        }
        "log" => {
            let summary: Vec<String> = st
                .entries
                .iter()
                .rev()
                .take(4)
                .map(|e| format!("#{} {}[{}]: {}", e.seq, e.sender, e.topic, e.payload))
                .collect();
            reply(h, &summary.join(" | "));
        }
        "clear" => {
            st.entries.clear();
            reply(h, &format!("cleared log (total_rx={})", st.ipc_count));
        }
        other => {
            reply(h, &format!("unknown ledger command: {other}"));
        }
    }
}
