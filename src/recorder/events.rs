use std::collections::BTreeMap;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Result;
use mcap::records::MessageHeader;
use serde::Serialize;

use super::Clock;

#[derive(Default)]
pub struct SessionEnd {
    state: Mutex<SessionEndState>,
}

#[derive(Default)]
struct SessionEndState {
    end_qpc: Option<u64>,
    latest_qpc: u64,
}

impl SessionEnd {
    pub fn is_stopped(&self) -> bool {
        self.state.lock().unwrap().end_qpc.is_some()
    }

    pub fn stop(&self) -> u64 {
        let mut state = self.state.lock().unwrap();
        // WASAPI can timestamp an accepted packet slightly ahead of its receipt.
        let latest_qpc = state.latest_qpc;
        *state
            .end_qpc
            .get_or_insert_with(|| Clock::now().max(latest_qpc))
    }

    fn include(&self, t_qpc: u64) -> bool {
        let mut state = self.state.lock().unwrap();
        if let Some(end_qpc) = state.end_qpc {
            return t_qpc <= end_qpc;
        }
        state.latest_qpc = state.latest_qpc.max(t_qpc);
        true
    }
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum Event {
    Key {
        vkey: u16,
        scancode: u16,
        flags: u16,
        down: bool,
        device_id: usize,
    },
    MouseButton {
        button: u8,
        down: bool,
        device_id: usize,
    },
    MouseDpi {
        dpi: u32,
        source: &'static str,
    },
    MouseMove {
        dx: i32,
        dy: i32,
        device_id: usize,
    },
    Wheel {
        delta: i16,
        horizontal: bool,
        device_id: usize,
    },
    Focus {
        focused: bool,
        rect: Option<[i32; 4]>,
    },
    Video {
        frame_idx: u64,
        capture_qpc: u64,
        pts_100ns: u64,
        width: u32,
        height: u32,
    },
    Audio {
        first_sample_qpc: Option<u64>,
        samples: u32,
        output_sample_offset: Option<u64>,
        skipped_samples: u32,
        device_position: u64,
        silent: bool,
        discontinuity: bool,
        timestamp_error: bool,
    },
    Present {
        present_qpc: u64,
        runtime: &'static str,
    },
    Game {
        data: serde_json::Value,
    },
    Drops {
        queue_overflows: u64,
    },
}

impl Event {
    fn topic(&self) -> &'static str {
        match self {
            Self::Key { .. } => "/input/key",
            Self::MouseButton { .. } => "/input/mouse_button",
            Self::MouseMove { .. } => "/input/mouse_move",
            Self::MouseDpi { .. } => "/input/mouse_dpi",
            Self::Wheel { .. } => "/input/wheel",
            Self::Focus { .. } => "/system/focus",
            Self::Video { .. } => "/video/frame",
            Self::Audio { .. } => "/audio/block",
            Self::Present { .. } => "/game/present",
            Self::Game { .. } => "/game/event",
            Self::Drops { .. } => "/system/drops",
        }
    }
}

#[derive(Serialize)]
struct Record {
    t_qpc: u64,
    #[serde(flatten)]
    event: Event,
}

#[derive(Clone)]
pub struct Events {
    tx: SyncSender<Record>,
    overflows: Arc<AtomicU64>,
    end: Arc<SessionEnd>,
}

impl Events {
    // Check before committing media to its track. The same timestamp can then
    // be sent even if stopping races with writing the accepted frame or packet.
    pub fn includes(&self, t_qpc: u64) -> bool {
        self.end.include(t_qpc)
    }

    pub fn send(&self, t_qpc: u64, event: Event) {
        if !self.includes(t_qpc) {
            return;
        }
        if let Err(TrySendError::Full(_)) = self.tx.try_send(Record { t_qpc, event }) {
            self.overflows.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn start(
        path: &Path,
        clock: Clock,
        end: Arc<SessionEnd>,
    ) -> Result<(Self, JoinHandle<Result<u64>>)> {
        let file = BufWriter::new(File::create(path)?);
        let options = mcap::WriteOptions::new()
            .compression(None)
            .chunk_size(Some(256 * 1024));
        let mut writer = mcap::Writer::with_options(file, options)?;
        let (tx, rx) = mpsc::sync_channel::<Record>(16_384);
        let overflows = Arc::new(AtomicU64::new(0));
        let drops = overflows.clone();
        let writer_end = end.clone();
        let thread = thread::spawn(move || {
            let mut channels = BTreeMap::new();
            let mut data = Vec::new();
            let mut write = |writer: &mut mcap::Writer<_>, record: Record| -> Result<()> {
                let topic = record.event.topic();
                let channel_id = match channels.get(topic) {
                    Some(id) => *id,
                    None => {
                        let id = writer.add_channel(0, topic, "json", &BTreeMap::new())?;
                        channels.insert(topic, id);
                        id
                    }
                };
                let time = clock.unix_ns(record.t_qpc);
                data.clear();
                serde_json::to_writer(&mut data, &record)?;
                writer.write_to_known_channel(
                    &MessageHeader {
                        channel_id,
                        sequence: 0,
                        log_time: time,
                        publish_time: time,
                    },
                    &data,
                )?;
                Ok(())
            };
            let interval = Duration::from_secs(2);
            let mut flush_at = Instant::now() + interval;
            loop {
                match rx.recv_timeout(flush_at.saturating_duration_since(Instant::now())) {
                    Ok(record) => write(&mut writer, record)?,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                if Instant::now() >= flush_at {
                    writer.flush()?;
                    flush_at = Instant::now() + interval;
                }
            }
            let queue_overflows = drops.load(Ordering::Relaxed);
            write(
                &mut writer,
                Record {
                    t_qpc: writer_end.stop(),
                    event: Event::Drops { queue_overflows },
                },
            )?;
            writer.finish()?;
            Ok(queue_overflows)
        });
        Ok((Self { tx, overflows, end }, thread))
    }
}

#[cfg(test)]
mod tests {
    use super::SessionEnd;

    #[test]
    fn stop_keeps_accepted_and_buffered_timestamps() {
        let end = SessionEnd::default();
        let t_qpc = u64::MAX - 1;
        assert!(end.include(t_qpc));
        assert_eq!(end.stop(), t_qpc);
        assert!(end.include(t_qpc - 1));
        assert!(end.include(t_qpc));
        assert!(!end.include(t_qpc + 1));
        assert_eq!(end.stop(), t_qpc);
    }
}
