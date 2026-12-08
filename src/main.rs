//! An application implementing a RAID 0 block device target over NVMe-oF or ublk using Rust
//! (through `rust-spdk`) and the Storage Performance Development Kit (SPDK).
use std::{
    collections::{HashMap, VecDeque},
    ffi::{CStr, CString},
    fmt::{self, Debug, Formatter},
    io::{IoSlice, IoSliceMut},
    mem::transmute,
    ops::ControlFlow,
    sync::{Arc, Weak},
};

use event_listener::{Event, listener};
use serde::Serialize;
use spdk::{
    Uuid,
    bdev::{
        BDev, BDevImpl, BDevOps, ClaimType::ReadManyWriteOne, Descriptor, EventHandler, EventType,
        IoChannelImpl, IoError, IoRequest, IoResult, IoType, ModuleInstance, ModuleOps, Owned,
        OwnedBy,
    },
    env::{CpuCore, CpuSet},
    errors::{EINVAL, ENOTSUP},
    log::{LogLevel, debug, error, info, log, register_component},
    runtime,
    sync::{Condvar, SpinLock},
    thread::{self, App, Thread, ThreadCell},
};
use ternary_rs::if_else;

register_component!(raid0rs);

/// An I/O queued to a stripe worker.
enum QueuedIo<'io> {
    Read {
        bufs: &'io mut [IoSliceMut<'io>],
        offset_blocks: u64,
        num_blocks: u64,
    },
    Write {
        bufs: &'io [IoSlice<'io>],
        offset_blocks: u64,
        num_blocks: u64,
    },
    Shutdown,
}

impl Debug for QueuedIo<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read {
                bufs,
                offset_blocks,
                num_blocks,
            } => f
                .debug_struct("Read")
                .field("bufs", &format_args!("[IoSliceMut<'_>; {}]", bufs.len()))
                .field("offset_blocks", offset_blocks)
                .field("num_blocks", num_blocks)
                .finish(),
            Self::Write {
                bufs,
                offset_blocks,
                num_blocks,
            } => f
                .debug_struct("Write")
                .field("bufs", &format_args!("[IoSlice<'_>; {}]", bufs.len()))
                .field("offset_blocks", offset_blocks)
                .field("num_blocks", num_blocks)
                .finish(),
            Self::Shutdown => write!(f, "Shutdown"),
        }
    }
}

/// The result handle for a queued I/O operation.
#[derive(Default)]
struct QueuedIoResult {
    result: SpinLock<Option<IoResult<()>>>,
    condvar: Condvar,
}

impl QueuedIoResult {
    /// Returns the result of the queued I/O operation, waiting asynchronously if necessary.
    async fn get_result(&self) -> IoResult<()> {
        self.condvar
            .wait_on_mutex(&self.result, |result| {
                if let Some(res) = result.take() {
                    return ControlFlow::Break(res);
                }

                ControlFlow::Continue(())
            })
            .await
    }

    /// Sets the result of the queued I/O operation and notifies any waiters.
    fn set_result(&self, res: IoResult<()>) {
        *self.result.lock() = Some(res);
        self.condvar.notify_one();
    }
}

/// An element in the I/O queue, consisting of the I/O itself and its result.
struct QueuedIoElem<'io> {
    io: QueuedIo<'io>,
    result: Arc<QueuedIoResult>,
}

impl<'io> QueuedIoElem<'io> {
    fn new(io: QueuedIo<'io>) -> Self {
        Self {
            io,
            result: Default::default(),
        }
    }
}

/// The inner state of a RAID 0 stripe worker, managing its I/O queue and availability event.
struct Raid0RsWorkerInner<'io> {
    worker: Weak<Raid0RsWorker<'io>>,
    io_queue: VecDeque<QueuedIoElem<'io>>,
    io_available: Event,
}

impl<'io> Raid0RsWorkerInner<'io> {
    /// Creates a new `Raid0RsWorkerInner` instance.
    fn new(worker: Weak<Raid0RsWorker<'io>>) -> Self {
        Self {
            worker,
            io_queue: VecDeque::new(),
            io_available: Event::new(),
        }
    }

    /// Enqueues an I/O operation to the worker's queue and returns its result handle.
    fn enqueue_io(&mut self, io: QueuedIo<'io>) -> Arc<QueuedIoResult> {
        debug!(raid0rs, "Enqueuing I/O {:?}", io);

        let queued_io_elem = QueuedIoElem::new(io);
        let queued_io_result = queued_io_elem.result.clone();

        self.io_queue.push_back(queued_io_elem);

        self.io_available.notify(1);

        queued_io_result
    }

    /// Enqueues a shutdown I/O operation and returns its result handle.
    fn shutdown(&mut self) -> Arc<QueuedIoResult> {
        self.enqueue_io(QueuedIo::Shutdown)
    }

    /// Processes I/O operations from the queue asynchronously until a shutdown is encountered.
    async fn process_io(&mut self) {
        let mut shutdown = None;

        // We only hold a strong reference count to the outer `Raid0RsWorker` worker until a
        // shutdown notification is received. The strong count must be released before notifying the
        // waiting thread to ensure that the child BDev descriptors are closed on the correct
        // thread, i.e. the main application thread sending the shutdown notification.
        if let Some(worker) = self.worker.upgrade() {
            shutdown = self.process_io_inner(&worker).await
        }

        if let Some(shutdown) = shutdown {
            shutdown.set_result(Ok(()));
        }
    }

    /// Processes I/O operations from the queue for the given worker until a shutdown is
    /// encountered.
    ///
    /// This is the inner processing loop that lives for the duration the inner worker holds a
    /// strong reference to its out `Raid0RsWorker`. This method is called by [`Self::process_io`].
    async fn process_io_inner(
        &mut self,
        worker: &Raid0RsWorker<'_>,
    ) -> Option<Arc<QueuedIoResult>> {
        let child_name = worker
            .child_desc
            .bdev()
            .name()
            .to_string_lossy()
            .to_string();
        info!(
            raid0rs,
            "Entering I/O processing for \"{}\" worker {} on core {}",
            child_name,
            worker.index(),
            CpuCore::current().id()
        );

        // FIXME: How do we avoid this cast here to convince the compiler that the descriptor
        // reference lives long enough?
        let child_desc = unsafe {
            transmute::<&Descriptor<'_, Raid0Rs<'_>>, &'io Descriptor<'_, Raid0Rs<'_>>>(
                &worker.child_desc,
            )
        };
        let child_ch = child_desc.io_channel().expect("channel allocated");

        loop {
            while let Some(queued_io) = self.io_queue.pop_front() {
                debug!(
                    raid0rs,
                    "Processing I/O {:?} for \"{}\" on worker {}",
                    queued_io.io,
                    child_name,
                    worker.index()
                );

                let res = match queued_io.io {
                    QueuedIo::Read {
                        bufs,
                        offset_blocks,
                        num_blocks,
                    } => {
                        child_ch
                            .read_vectored_blocks_at(
                                child_desc,
                                &mut *bufs,
                                offset_blocks,
                                num_blocks,
                            )
                            .await
                    }
                    QueuedIo::Write {
                        bufs,
                        offset_blocks,
                        num_blocks,
                    } => {
                        child_ch
                            .write_vectored_blocks_at(child_desc, bufs, offset_blocks, num_blocks)
                            .await
                    }
                    QueuedIo::Shutdown => {
                        let shutdown = Some(queued_io.result);

                        while let Some(queued_io) = self.io_queue.pop_front() {
                            queued_io.result.set_result(Err(IoError::Aborted));
                        }

                        info!(
                            raid0rs,
                            "Exiting I/O processing for \"{}\" on core {}",
                            child_name,
                            CpuCore::current().id()
                        );

                        return shutdown;
                    }
                };

                log!(
                    component: raid0rs,
                    if_else!(res.is_err(), LogLevel::Error, LogLevel::Debug),
                    "Completing I/O with result {:?} for \"{}\" on worker {}",
                    res, child_name, worker.index()
                );

                queued_io.result.set_result(res);
            }

            debug!(raid0rs, "Waiting for I/O on \"{}\"", child_name);
            listener!(&self.io_available => io_available);

            io_available.await;
        }
    }
}

/// A type alias for the worker thread handling I/O for the RAID 0 BDev.
type Raid0RsWorkerThread = Thread<thread::OwnedBy<'static, Raid0RsModule>>;

/// A worker handling I/O for a specific child BDev in the RAID 0 array.
struct Raid0RsWorker<'child> {
    index: u32,
    child_desc: Descriptor<'child, Raid0Rs<'child>>,
    inner: ThreadCell<thread::OwnedBy<'static, Raid0RsModule>, Raid0RsWorkerInner<'child>>,
}

unsafe impl Send for Raid0RsWorker<'_> {}

impl<'child> Raid0RsWorker<'child> {
    /// Creates a new `Raid0RsWorker` for the given child BDev and spawns its I/O processing loop.
    async fn new(
        index: u32,
        thread: Raid0RsWorkerThread,
        child_desc: Descriptor<'child, Raid0Rs<'child>>,
    ) -> Arc<Self> {
        let this = Arc::new_cyclic(|worker| Self {
            index,
            child_desc,
            inner: ThreadCell::new(thread, Raid0RsWorkerInner::new(worker.clone())),
        });

        this.inner
            .with(move || {
                move |inner| unsafe {
                    thread::spawn_local_detached(async move { inner.process_io().await });
                }
            })
            .await;

        this
    }

    /// Returns the index of this worker within the RAID 0 array.
    #[inline(always)]
    fn index(&self) -> u32 {
        self.index
    }

    /// Processes an I/O request for this worker asynchronously, mapping it to the appropriate
    /// stripe and span.
    ///
    /// This method calculates the correct offset within the stripe for the I/O request and enqueues
    /// it for processing by the worker's inner loop. It asynchronously returns the result of the
    /// I/O operation.
    async fn process_io<'io>(&self, io: &'io mut IoRequest<()>, span_blocks: u64) -> IoResult<()>
    where
        'io: 'child,
    {
        let mut offset_blocks = io.offset_blocks();
        let num_blocks = io.num_blocks();

        debug!(
            raid0rs,
            "Processing {:?} I/O: offset_blocks={}, num_blocks={}",
            io.io_type(),
            offset_blocks,
            num_blocks
        );

        let stripe_blocks = io.bdev().optimal_io_boundary() as u64;
        let span_index = offset_blocks / span_blocks;
        let worker_index = self.index() as u64;

        debug_assert!((offset_blocks % span_blocks) >= (worker_index * stripe_blocks));

        offset_blocks = (offset_blocks % span_blocks) - (worker_index * stripe_blocks);

        debug_assert!(offset_blocks + num_blocks <= stripe_blocks);

        offset_blocks += span_index * stripe_blocks;

        let queued_io = match io.io_type() {
            IoType::Read => QueuedIo::Read {
                bufs: io.buffers_mut(),
                offset_blocks,
                num_blocks,
            },
            IoType::Write => QueuedIo::Write {
                bufs: io.buffers(),
                offset_blocks,
                num_blocks,
            },
            _ => {
                error!("Unsupported I/O type: {:?}", io.io_type());
                return Err(ENOTSUP.into());
            }
        };

        let result = self
            .inner
            .with(move || move |inner| inner.enqueue_io(queued_io))
            .await;

        result.get_result().await
    }

    async fn shutdown(&self) {
        let shutdown = self.inner.with(|| |inner| inner.shutdown()).await;

        shutdown.get_result().await.expect("worker shutdown");
    }
}

/// The minimum number of child block devices required for a RAID 0 array.
const MIN_CHILD_COUNT: usize = 2;

/// A RAID 0 block device as a plugin to the Storage Performance Development Kit (SPDK).
#[derive(Default)]
struct Raid0Rs<'child> {
    span_blocks: u64,
    workers: Vec<Arc<Raid0RsWorker<'child>>>,
}

unsafe impl Send for Raid0Rs<'_> {}
unsafe impl Sync for Raid0Rs<'_> {}

impl<'child> Raid0Rs<'child> {
    /// Creates a new RAID 0 block device with the specified parameters.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the RAID 0 block device.
    /// * `uuid` - An optional UUID for the RAID 0 block device. If `None`, a UUID will be generated
    ///   automatically.
    /// * `stripe_size` - The size of each stripe in bytes.
    /// * `cpu_mask` - The CPU mask specifying which cores can handle I/O for this device.
    /// * `children` - A list of child block device names to be included in the RAID 0 array.
    ///
    /// # Returns
    ///
    /// A `spdk::Result` containing the created block device or an error if creation fails.
    async fn create_bdev(
        name: &CStr,
        uuid: Option<Uuid>,
        stripe_size: u32,
        cpu_mask: CpuSet,
        children: Vec<&str>,
    ) -> spdk::Result<BDev<Owned>> {
        debug_assert!(
            thread::is_application(),
            "Raid0Rs must be created on the application thread"
        );

        let mut block_size = 0;
        let mut num_blocks = 0;

        // We need at least 2 children
        if children.len() < MIN_CHILD_COUNT {
            return Err(EINVAL);
        }

        // Open the children and derive the RAID-5 block size and count.
        let mut child_bdevs = Vec::with_capacity(children.len());

        for child in children {
            let child = CString::new(child).or(Err(EINVAL))?;
            let child_bdev = BDev::from_name(child.as_c_str())?;

            if block_size == 0 {
                debug_assert!(num_blocks == 0);
                block_size = child_bdev.logical_block_size();
                num_blocks = child_bdev.logical_block_count();
            } else if block_size != child_bdev.logical_block_size()
                || num_blocks != child_bdev.logical_block_count()
            {
                return Err(EINVAL);
            }

            child_bdevs.push(child_bdev);
        }

        // The stripe size must be a multiple of the block size.
        if !stripe_size.is_multiple_of(block_size) {
            return Err(EINVAL);
        }

        // The stripe size muust be equal to or larger than the block size.
        let stripe_blocks = stripe_size / block_size;

        if stripe_blocks == 0 {
            return Err(EINVAL);
        }

        num_blocks *= child_bdevs.len() as u64;

        let span_blocks = stripe_blocks as u64 * child_bdevs.len() as u64;

        Raid0RsModule::new_bdev_builder(name, block_size, num_blocks)
            .with_uuid(uuid)
            .with_optimal_io_boundary(stripe_blocks)
            .with_split_on_optimal_io_boundary(true)
            .build_with_context_in_place(async move |mut ctx| {
                let this = ctx.write(Self {
                    span_blocks,
                    workers: Vec::with_capacity(child_bdevs.len()),
                });

                for (child_index, child_bdev) in child_bdevs.into_iter().enumerate() {
                    let thread = Raid0RsModule::instance()
                        .ctx()
                        .get_worker(cpu_mask.clone())
                        .await;

                    let child_desc = child_bdev.claim(
                        ReadManyWriteOne(c"Raid0Rs"),
                        Raid0RsModule::instance(),
                        &this,
                    )?;

                    this.workers
                        .push(Raid0RsWorker::new(child_index as u32, thread, child_desc).await);
                }

                Ok(())
            })
            .await
    }

    /// Returns the number of blocks in a single span of the RAID 0 array.
    #[inline(always)]
    fn span_blocks(&self) -> u64 {
        self.span_blocks
    }

    /// Returns the index of the worker responsible for the given offset within the RAID 0 array.
    ///
    /// # Arguments
    ///
    /// * `offset_blocks` - The offset within the RAID 0 array in blocks.
    /// * `stripe_blocks` - The number of blocks per stripe.
    fn get_worker_idx(&self, offset_blocks: u64, stripe_blocks: u32) -> usize {
        (offset_blocks / stripe_blocks as u64) as usize % self.workers.len()
    }

    /// Returns the worker responsible for the given offset within the RAID 0 array.
    ///
    /// # Arguments
    ///
    /// * `offset_blocks` - The offset within the RAID 0 array in blocks.
    /// * `stripe_blocks` - The number of blocks per stripe.
    fn get_worker_for_offset(
        &self,
        offset_blocks: u64,
        stripe_blocks: u32,
    ) -> &'child Raid0RsWorker<'_> {
        let worker_idx = self.get_worker_idx(offset_blocks, stripe_blocks);

        &self.workers[worker_idx]
    }
}

impl<'child> AsRef<Raid0Rs<'child>> for Raid0Rs<'child> {
    fn as_ref(&self) -> &Self {
        self
    }
}

impl<'child> BDevOps for Raid0Rs<'child> {
    type ChannelContext = ();

    type IoContext = ();

    type IoError = IoError;

    async fn destruct(&mut self) -> spdk::Result<()> {
        while let Some(worker) = self.workers.pop() {
            worker.shutdown().await;
        }

        Ok(())
    }

    fn io_type_supported(&self, io_type: spdk::bdev::IoType) -> bool {
        matches!(io_type, IoType::Read | IoType::Write)
    }

    fn new_io_channel(&mut self) -> spdk::Result<Self::ChannelContext> {
        Ok(())
    }

    async fn handle_io<'io>(
        this: &'io BDevImpl<Self>,
        _channel: &'io IoChannelImpl<Self::ChannelContext>,
        io: &'io mut IoRequest<Self::IoContext>,
    ) -> IoResult<()> {
        // SAFETY: We "extend" the inferred child BDev lifetime parameter of the `Raid0Rs` structure
        // to match the I/O lifetime since child BDev will live for the processing duration of this
        // I/O request.
        let this = unsafe { transmute::<&BDevImpl<Raid0Rs<'_>>, &BDevImpl<Raid0Rs<'io>>>(this) };

        let worker = this
            .ctx()
            .get_worker_for_offset(io.offset_blocks(), io.bdev().optimal_io_boundary());

        worker.process_io(io, this.ctx().span_blocks()).await
    }
}

impl EventHandler for Raid0Rs<'_> {
    fn handle_event(&self, _event: EventType, _device: &BDev<OwnedBy<'_, Self>>) {
        // TODO: Add event handling
    }
}

/// Inner structure for the Raid0Rs module, managing worker threads and block devices.
#[derive(Debug, Default)]
struct Raid0RsModuleInner {
    workers: Vec<Thread<thread::Owned>>,
    next_worker: usize,
    bdevs: HashMap<CString, BDev<Owned>>,
}

impl Raid0RsModuleInner {
    fn init(&mut self) {
        runtime::reactors().for_each(|r| {
            let core = r.core();
            let worker_name = CString::new(format!("Raid0Rs Disk Worker {}", core.id()))
                .expect("worker name created");
            let worker = Thread::new(worker_name.as_c_str(), &core.into()).expect("worker created");

            self.workers.push(worker);
        });
    }

    fn fini(&mut self) {
        self.workers.clear();
    }
}

/// The Raid0Rs module, providing an interface for creating and managing RAID 0 block devices.
#[derive(Debug, Default)]
#[spdk::module(product_name = "Raid0Rs Disk")]
struct Raid0RsModule {
    inner: ThreadCell<App, Raid0RsModuleInner>,
}

impl Raid0RsModule {
    /// Creates a new RAID 0 block device with the specified parameters.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the RAID 0 block device.
    /// * `uuid` - An optional UUID for the RAID 0 block device. If `None`, a UUID will be generated
    ///   automatically.
    /// * `stripe_size` - The size of each stripe in bytes.
    /// * `cpu_mask` - An optional CPU mask specifying which cores can handle I/O for this device.
    ///   If `None`, all cores assigned to the application will be used.
    /// * `children` - A list of child block device names to be included in the RAID 0 array.
    ///
    /// # Returns
    ///
    /// A `spdk::Result` containing the created block device or an error if creation fails.
    async fn create_bdev(
        &self,
        name: &str,
        uuid: Option<Uuid>,
        stripe_size: u32,
        cpu_mask: Option<CpuSet>,
        children: Vec<&'_ str>,
    ) -> spdk::Result<BDev<OwnedBy<'_, Self>>> {
        let cpu_mask = cpu_mask.unwrap_or_default();

        info!(
            raid0rs,
            "Creating Raid0Rs BDev with name {:?}, uuid {:?}, stripe_size {}, cpu_mask {} and children {:?}",
            name,
            uuid,
            stripe_size,
            cpu_mask,
            children
        );
        debug_assert!(
            thread::is_application(),
            "create_bdev must be called on the application thread"
        );

        let name = CString::new(name).or(Err(EINVAL))?;
        let raid0rs =
            Raid0Rs::create_bdev(name.as_c_str(), uuid, stripe_size, cpu_mask, children).await?;
        let inner_fn = move |inner: &mut Raid0RsModuleInner| {
            let bdev = unsafe { BDev::with_owner(self, &raid0rs) };

            inner.bdevs.insert(name, raid0rs);

            bdev
        };

        Ok(unsafe { self.inner.with_unchecked(inner_fn) })
    }

    /// Destroys the RAID 0 block device with the specified name.
    async fn destroy_bdev(&self, name: &str) -> spdk::Result<()> {
        debug_assert!(
            thread::is_application(),
            "create_bdev must be called on the application thread"
        );

        let name = CString::new(name).or(Err(EINVAL))?;
        let inner_fn = move |inner: &mut Raid0RsModuleInner| inner.bdevs.remove(&name);

        if let Some(raid0rs) = unsafe { self.inner.with_unchecked(inner_fn) } {
            return raid0rs.destroy().await;
        }

        Ok(())
    }

    /// Returns a worker thread that can handle I/O for the specified CPU mask.
    async fn get_worker(&'static self, cpu_mask: CpuSet) -> Thread<thread::OwnedBy<'static, Self>> {
        self.inner
            .with(move || {
                move |inner| {
                    loop {
                        let worker = inner.next_worker;

                        inner.next_worker += 1;
                        if inner.next_worker >= inner.workers.len() {
                            inner.next_worker = 0;
                        }

                        let worker_thread = &inner.workers[worker];
                        let mut allowed_cpus = worker_thread.cpuset();

                        allowed_cpus &= &cpu_mask;

                        if allowed_cpus.count() > 0 {
                            return unsafe { Thread::with_owner(self, &inner.workers[worker]) };
                        }
                    }
                }
            })
            .await
    }
}

impl ModuleOps for Raid0RsModule {
    type BDev<'bdev> = Raid0Rs<'bdev>;

    async fn init(&self) {
        debug_assert!(
            thread::is_application(),
            "init must be called on the application thread"
        );

        unsafe { self.inner.with_unchecked(Raid0RsModuleInner::init) };
    }

    async fn fini(&self) {
        debug_assert!(
            thread::is_application(),
            "fini must be called on the application thread"
        );

        unsafe { self.inner.with_unchecked(Raid0RsModuleInner::fini) };
    }
}

/// Response structure for the `bdev_raid0rs_create` JSON-RPC method.
#[derive(Serialize)]
pub struct CreateRaid0RsBDevResponse {
    uuid: Uuid,
}

/// A JSON-RPC function for creating a RAID 0 block device.
///
/// # Arguments
///
/// * `name` - The name of the RAID 0 block device.
/// * `uuid` - An optional UUID for the RAID 0 block device. If `None`, a UUID will be generated
///   automatically.
/// * `stripe_size` - The size of each stripe in bytes.
/// * `cpu_mask` - An optional CPU mask specifying which cores can handle I/O for this device. If
///   `None`, all cores assigned to the application will be used.
/// * `children` - A list of child block device names to be included in the RAID 0 array.
///
/// # Returns
///
/// A `spdk::Result` containing the response with the UUID of the created block device or an error
/// if creation fails.
#[spdk::jsonrpc]
#[allow(clippy::needless_lifetimes)]
async fn bdev_raid0rs_create<'call>(
    name: &str,
    uuid: Option<Uuid>,
    stripe_size: u32,
    cpu_mask: Option<CpuSet>,
    children: Vec<&'call str>,
) -> spdk::Result<CreateRaid0RsBDevResponse> {
    let uuid = Raid0RsModule::instance()
        .ctx()
        .create_bdev(name, uuid, stripe_size, cpu_mask, children)
        .await?
        .uuid();

    Ok(CreateRaid0RsBDevResponse { uuid })
}

/// A JSON-RPC function for deleting a RAID 0 block device.
#[spdk::jsonrpc]
async fn bdev_raid0rs_delete(name: &str) -> spdk::Result<()> {
    Raid0RsModule::instance().ctx().destroy_bdev(name).await
}

/// The main entry point for the application. This function initializes the runtime and waits for
/// shutdown.
#[spdk::main]
async fn main() {
    runtime::wait_for_shutdown().await;
}
