use std::path::PathBuf;
use std::ptr;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use windows::Win32::Media::MediaFoundation::{MFCreateMemoryBuffer, MFCreateSample};
use windows_capture::frame::Frame;

use super::ComApartment;
use super::nv12_encoder::{MediaFoundation, QUEUE_CAPACITY, VideoFrame, open_video, write_video};

pub struct Encoder {
    free: Receiver<Vec<u8>>,
    frames: SyncSender<VideoFrame<Vec<u8>>>,
    worker: JoinHandle<Result<()>>,
}

impl Encoder {
    pub fn start((width, height): (u32, u32), path: PathBuf, h264: bool) -> Result<Self> {
        ensure!(
            width.is_multiple_of(2) && height.is_multiple_of(2),
            "NV12 requires even dimensions"
        );
        let (recycle, free) = mpsc::sync_channel(QUEUE_CAPACITY);
        for _ in 0..QUEUE_CAPACITY {
            recycle.send(Vec::new())?;
        }
        let (frames, pending) = mpsc::sync_channel::<VideoFrame<Vec<u8>>>(QUEUE_CAPACITY);
        let (ready, prepared) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("software-video-encoder".into())
            .spawn(move || {
                let _com = ComApartment::new()?;
                let _mf = MediaFoundation::start()?;
                let (writer, stream) = open_video(&path, None, width, height, h264)?;
                if ready.send(()).is_err() {
                    return Ok(());
                }
                write_video(
                    &writer,
                    stream,
                    pending,
                    |writer, stream, frame, duration| {
                        unsafe {
                            let length = u32::try_from(frame.data.len())?;
                            let buffer = MFCreateMemoryBuffer(length)?;
                            let mut destination = ptr::null_mut();
                            buffer.Lock(&mut destination, None, None)?;
                            ptr::copy_nonoverlapping(
                                frame.data.as_ptr(),
                                destination,
                                frame.data.len(),
                            );
                            buffer.Unlock()?;
                            buffer.SetCurrentLength(length)?;
                            let _ = recycle.try_send(frame.data);
                            let sample = MFCreateSample()?;
                            sample.AddBuffer(&buffer)?;
                            sample.SetSampleTime(frame.pts)?;
                            sample.SetSampleDuration(duration)?;
                            writer.WriteSample(stream, &sample)?;
                        }
                        Ok(())
                    },
                )
            })?;
        let encoder = Self {
            free,
            frames,
            worker,
        };
        match prepared.recv_timeout(Duration::from_secs(10)) {
            Ok(()) => Ok(encoder),
            Err(RecvTimeoutError::Disconnected) => {
                encoder.finish()?;
                Err(anyhow!("The software sink writer stopped during startup"))
            }
            Err(RecvTimeoutError::Timeout) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Timed out preparing the software sink writer",
            )
            .into()),
        }
    }

    pub fn is_finished(&self) -> bool {
        self.worker.is_finished()
    }

    pub fn enqueue(&self, frame: &mut Frame<'_>, pts: i64) -> Result<bool> {
        let mut nv12 = match self.free.try_recv() {
            Ok(buffer) => buffer,
            Err(TryRecvError::Empty) => return Ok(false),
            Err(TryRecvError::Disconnected) => {
                return Err(anyhow!("The software encoder disconnected"));
            }
        };
        let mut bgra = frame
            .buffer()
            .context("Reading the captured frame for software encoding")?;
        let (width, height, pitch) = (
            bgra.width() as usize,
            bgra.height() as usize,
            bgra.row_pitch() as usize,
        );
        bgra_to_nv12(bgra.as_raw_buffer(), width, height, pitch, &mut nv12);
        // Every queued frame already owns a buffer from the equally sized pool.
        self.frames
            .send(VideoFrame { data: nv12, pts })
            .context("Submitting a software video frame")?;
        Ok(true)
    }

    pub fn finish(self) -> Result<()> {
        drop(self.frames);
        self.worker
            .join()
            .map_err(|_| anyhow!("Software video encoder thread panicked"))?
    }
}

fn bgra_to_nv12(bgra: &[u8], width: usize, height: usize, pitch: usize, nv12: &mut Vec<u8>) {
    let pixels = width * height;
    nv12.resize(pixels + pixels / 2, 0);
    let (luma, chroma) = nv12.split_at_mut(pixels);
    for y in (0..height).step_by(2) {
        for x in (0..width).step_by(2) {
            let (mut red, mut green, mut blue) = (0, 0, 0);
            for row in y..y + 2 {
                for column in x..x + 2 {
                    let offset = row * pitch + column * 4;
                    let b = i32::from(bgra[offset]);
                    let g = i32::from(bgra[offset + 1]);
                    let r = i32::from(bgra[offset + 2]);
                    luma[row * width + column] =
                        (16 + ((47 * r + 157 * g + 16 * b + 128) >> 8)) as u8;
                    red += r;
                    green += g;
                    blue += b;
                }
            }
            // BT.709 limited-range chroma averaged over each 2×2 block.
            let offset = y / 2 * width + x;
            chroma[offset] = (128 + ((-26 * red - 86 * green + 112 * blue + 512) >> 10)) as u8;
            chroma[offset + 1] = (128 + ((112 * red - 102 * green - 10 * blue + 512) >> 10)) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::bgra_to_nv12;

    #[test]
    fn converts_a_padded_bgra_block_to_limited_range_nv12() {
        let row = [0, 0, 255, 255, 0, 0, 255, 255, 42, 42, 42, 42];
        let mut nv12 = Vec::new();
        bgra_to_nv12(&[row, row].concat(), 2, 2, row.len(), &mut nv12);
        assert_eq!(nv12, [63, 63, 63, 63, 102, 240]);
    }
}
