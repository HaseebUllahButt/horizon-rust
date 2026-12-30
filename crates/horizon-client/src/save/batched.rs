//! A world with GPU Chunk Loading deflates its chunk records in batches. An encoder thread in front
//! of the region writer makes their raw NBT on the save pool and hands it to a deflate thread. The
//! writer gets every submission in the order it was made and does the usual CPU work for whatever
//! has no result, so what it guarantees is the same.
use super::writes::Submission;
use super::*;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// Deflates many streams at once. Each result is a whole zlib stream, or `None` to leave that one to
/// the CPU.
pub trait BatchDeflater {
    fn deflate(&mut self, streams: &[&[u8]]) -> Vec<Option<Vec<u8>>>;
}

/// Makes the deflater, on the deflate thread, when a save first wants one.
type Open =
    Arc<dyn Fn() -> std::result::Result<Box<dyn BatchDeflater>, String> + Send + Sync + 'static>;

/// Fewer chunks than this cost the GPU more than they cost the CPU.
const FEWEST: usize = 8;
/// How long a batch waits to fill while no one waits for its writes.
const LINGER: Duration = Duration::from_millis(20);
/// The deflater and the buffers are given back after this long without a batch.
const IDLE: Duration = Duration::from_secs(10);

/// A batch's zlib streams by write sequence number; what is missing is the writer's to deflate.
pub(super) type Deflated = Arc<OnceLock<HashMap<u64, Vec<u8>>>>;

/// Raw NBT buffers, used again from one batch to the next.
type Spare = Arc<Mutex<Vec<Vec<u8>>>>;

/// The way to a world's deflate thread, which ends once nothing holds one.
struct Deflate {
    jobs: mpsc::SyncSender<Job>,
    ready: Arc<AtomicBool>,
    spare: Spare,
}

/// A batch on its way to the deflater. The writer waits for `out`, so dropping the job settles it.
struct Job {
    raws: Vec<(u64, Vec<u8>)>,
    out: Deflated,
}

impl Job {
    fn new() -> Self {
        Self {
            raws: Vec::new(),
            out: Default::default(),
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let _ = self.out.set(HashMap::new());
    }
}

impl SaveDir {
    /// Deflate this folder's chunk records `batch` at a time with what `open` makes. Set before
    /// this folder saves.
    pub fn deflate_in_batches(
        &mut self,
        batch: usize,
        open: impl Fn() -> std::result::Result<Box<dyn BatchDeflater>, String> + Send + Sync + 'static,
    ) {
        self.batching = Some(Batching {
            batch,
            open: Arc::new(open),
            deflate: Default::default(),
        });
    }

    /// Deflate with `other`'s thread, so that the levels of one world share one deflater. Set before
    /// this folder saves.
    pub fn share_deflater(&mut self, other: &SaveDir) {
        self.batching.clone_from(&other.batching);
    }
}

#[derive(Clone)]
pub(super) struct Batching {
    batch: usize,
    open: Open,
    /// Started by the first folder that saves; None if it can't be.
    deflate: Arc<OnceLock<Option<Deflate>>>,
}

impl Batching {
    fn thread(&self) -> Option<&Deflate> {
        self.deflate
            .get_or_init(|| {
                let spare = Spare::default();
                let ready = Arc::new(AtomicBool::new(false));
                // One batch waits while another deflates and the next is encoded.
                let (jobs, take) = mpsc::sync_channel(1);
                let (buffers, open, is_ready) = (spare.clone(), self.open.clone(), ready.clone());
                std::thread::Builder::new()
                    .name("horizon-save-deflate".into())
                    .spawn(move || deflate(&open, take, &is_ready, &buffers))
                    .ok()?;
                Some(Deflate { jobs, ready, spare })
            })
            .as_ref()
    }

    /// Where to send submissions so that they reach `writer` with their batches deflating; `writer`
    /// itself if the thread can't start.
    pub(super) fn start(self, writer: mpsc::Sender<Submission>) -> mpsc::Sender<Submission> {
        let (send, receive) = mpsc::channel();
        let to = writer.clone();
        // Encoding a record can enter a wasm mod, which needs the guest stack.
        match horizon_guest_stack::spawn("horizon-save-encoder".into(), move || {
            self.encode(receive, to);
        }) {
            Ok(_) => send,
            Err(_) => writer,
        }
    }

    fn encode(self, from: mpsc::Receiver<Submission>, writer: mpsc::Sender<Submission>) {
        let Some(Deflate { jobs, ready, spare }) = self.thread() else {
            for submission in from {
                if writer.send(submission).is_err() {
                    break;
                }
            }
            return;
        };
        let mut next = None;
        while let Some(first) = next.take().or_else(|| from.recv().ok()) {
            if !batchable(&first) || !ready.load(Ordering::Acquire) {
                // Ask for the deflater; the CPU saves until it is there.
                if batchable(&first) {
                    let _ = jobs.try_send(Job::new());
                }
                if writer.send(first).is_err() {
                    break;
                }
                continue;
            }
            let mut count = first.batch.1.len();
            let mut group = vec![first];
            let deadline = Instant::now() + LINGER;
            while count < self.batch && group.last().is_some_and(|s| s.reply.is_none()) {
                match from.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(more) if batchable(&more) => {
                        count += more.batch.1.len();
                        group.push(more);
                    }
                    Ok(other) => {
                        next = Some(other);
                        break;
                    }
                    Err(_) => break,
                }
            }
            let records: Vec<(u64, Record)> = group
                .iter()
                .flat_map(|s| &s.batch.1)
                .filter(|(_, record, ..)| !record.deletes())
                .map(|(_, record, sequence, _)| (*sequence, record.clone()))
                .collect();
            let batches: Vec<_> = records
                .chunks(self.batch)
                .filter(|batch| batch.len() >= FEWEST)
                .map(|batch| (Job::new(), batch))
                .collect();
            let slots: Vec<Deflated> = batches.iter().map(|(job, _)| job.out.clone()).collect();
            let mut gone = false;
            for mut submission in group {
                submission.deflated.clone_from(&slots);
                gone |= writer.send(submission).is_err();
            }
            if gone {
                break;
            }
            for (mut job, batch) in batches {
                job.raws = raw(batch, spare);
                if jobs.send(job).is_err() {
                    ready.store(false, Ordering::Release);
                }
            }
        }
    }
}

/// Whether a submission's records may be deflated ahead of the writer.
fn batchable(submission: &Submission) -> bool {
    submission.batch.0 == Folder::Region
        && submission.together.is_none()
        && Compression::selected() == Compression::Zlib
}

/// Each record's NBT, made on the save pool. One that fails is left out, for the writer to report.
fn raw(records: &[(u64, Record)], spare: &Spare) -> Vec<(u64, Vec<u8>)> {
    let records: Arc<[(u64, Record)]> = records.into();
    let slots: Arc<Vec<OnceLock<(u64, Vec<u8>)>>> =
        Arc::new(records.iter().map(|_| OnceLock::new()).collect());
    let (from, to, spare) = (records.clone(), slots.clone(), spare.clone());
    super::compression_pool::pool().run(records.len(), move |i| {
        let (sequence, record) = &from[i];
        let mut bytes = spare
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_default();
        bytes.clear();
        let written = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            record.ensure_saveable().is_ok()
                && matches!(
                    record.bytes_into(Limits::chunks(), Folder::Region, &mut bytes),
                    Ok(true)
                )
        }));
        if written.unwrap_or(false) {
            let _ = to[i].set((*sequence, bytes));
        }
    });
    // `run` has dropped the closure, so the slots are ours again.
    let slots = Arc::try_unwrap(slots).unwrap_or_default();
    slots.into_iter().filter_map(OnceLock::into_inner).collect()
}

fn deflate(open: &Open, jobs: mpsc::Receiver<Job>, ready: &AtomicBool, spare: &Spare) {
    let mut deflater = None;
    loop {
        let mut job = match jobs.recv_timeout(IDLE) {
            Ok(job) => job,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                ready.store(false, Ordering::Release);
                deflater = None;
                *spare
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Vec::new();
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        let made = match &mut deflater {
            Some(made) => made,
            None => match open() {
                Ok(made) => deflater.insert(made),
                Err(why) => {
                    log::warn!("Horizon: chunks are compressed on the CPU: {why}");
                    return;
                }
            },
        };
        ready.store(true, Ordering::Release);
        if job.raws.is_empty() {
            continue;
        }
        let streams: Vec<&[u8]> = job.raws.iter().map(|(_, raw)| &raw[..]).collect();
        let results = job.raws.iter().zip(made.deflate(&streams));
        let results: HashMap<_, _> = results
            .filter_map(|((sequence, _), z)| Some((*sequence, z?)))
            .collect();
        // Nothing of a whole batch: the deflater has given up, as after a GPU error.
        if results.is_empty() {
            ready.store(false, Ordering::Release);
            log::warn!("Horizon: chunks are compressed on the CPU: the deflater returned none");
            return;
        }
        let _ = job.out.set(results);
        let mut spare = spare
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        spare.extend(
            (job.raws.drain(..).map(|(_, raw)| raw))
                .filter(|raw| raw.capacity() <= horizon_world::region::RETAINED_DECODE_BYTES),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deflates every other stream and leaves the rest to the writer.
    struct Half(Arc<AtomicUsize>);

    impl BatchDeflater for Half {
        fn deflate(&mut self, streams: &[&[u8]]) -> Vec<Option<Vec<u8>>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            (streams.iter().enumerate())
                .map(|(i, raw)| (i % 2 == 0).then(|| Compression::Zlib.encode(raw).unwrap()))
                .collect()
        }
    }

    #[test]
    fn batched_saves_keep_the_latest_record_of_every_chunk() {
        let _codec = super::super::compression_pool::holding_selected_codec();
        let dir = tempfile::tempdir().unwrap();
        let mut save = SaveDir::new(dir.path().to_path_buf(), LevelShape::OVERWORLD);
        let batches = Arc::new(AtomicUsize::new(0));
        let counted = batches.clone();
        save.deflate_in_batches(16, move || Ok(Box::new(Half(counted.clone()))));
        let records = |version: i32| {
            (0..40)
                .map(|x| {
                    let root = NamedTag {
                        name: Default::default(),
                        tag: Tag::compound([("version", Tag::Int(version + x))]),
                    };
                    ((x, 0), Some(root))
                })
                .collect::<Vec<_>>()
        };
        // The first saves are the CPU's, while the deflater opens.
        let mut version = 0;
        while batches.load(Ordering::Relaxed) == 0 {
            version += 100;
            save.write_records("region", records(version), false)
                .unwrap();
            version += 100;
            save.write_records("region", records(version), false)
                .unwrap();
            save.flush().unwrap();
            assert!(version < 100_000, "no batch reached the deflater");
        }
        drop(save);
        for x in 0..40 {
            let path = dir.path().join(format!("region/r.{}.0.mca", x >> 5));
            let record = RegionFile::open(&path)
                .unwrap()
                .read(ChunkPos::new(x, 0))
                .unwrap()
                .unwrap();
            let root = record.nbt(Limits::saved()).unwrap();
            assert_eq!(root.tag.get("version"), Some(&Tag::Int(version + x)));
        }
    }
}
